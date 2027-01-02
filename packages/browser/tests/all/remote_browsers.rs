//! The Browser Tick with browsers on other computers, against a stand-in for Tickloop's Daemon that
//! serves the real socket.

use std::{
    path::{Path, PathBuf},
    process::Child,
    sync::mpsc as std_mpsc,
    time::Duration,
};

use serde_json::{Value, json};
use tick_browser::EXTENSION_VERSION;
use tick_relay::{ServedSocket, frame, peer, remote_browsers_directory, serve_remote_browsers};
use tokio::{runtime::Runtime, sync::mpsc};

use crate::{
    native_visible_stdio::{
        assert_quiet, describe, frame_where, hello, hosted_browser, named_browser, request, stop,
        update_where,
    },
    support::MESSAGE_TIMEOUT,
};

/// How long the Tick is watched for something it must not do: it looks for browsers every second.
const QUIET_TIME: Duration = Duration::from_millis(2500);

/// One connection of the Tick to the stand-in. Dropping it closes the connection.
struct Connection {
    /// What the Tick sent first, which says what the connection is for.
    purpose: Value,
    messages: std_mpsc::Receiver<Value>,
    outbound: mpsc::UnboundedSender<Value>,
}

impl Connection {
    fn send(&self, message: Value) {
        self.outbound.send(message).unwrap();
    }

    fn receive(&self) -> Value {
        self.messages
            .recv_timeout(MESSAGE_TIMEOUT)
            .expect("the Tick sent nothing in time")
    }

    /// Waits until the Tick has closed the connection, and fails if it sends anything before.
    fn assert_closed(&self) {
        assert_eq!(
            self.messages.recv_timeout(MESSAGE_TIMEOUT),
            Err(std_mpsc::RecvTimeoutError::Disconnected)
        );
    }

    /// Answers the Tick's `open` with the extension's `hello`.
    fn open_session(&self, session: &str) {
        let open = self.receive();
        assert_eq!(
            (&open["type"], &open["session"]),
            (&json!("open"), &json!(session))
        );
        let mut hello = hello();
        hello.as_object_mut().unwrap().remove("protocol");
        self.send(hello);
    }
}

/// The Daemon of the config root in `home`, for as long as it lives.
struct Daemon {
    connections: std_mpsc::Receiver<Connection>,
    _runtime: Runtime,
}

impl Daemon {
    fn start(home: &Path) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let directory = socket_directory(home);
        let served = runtime
            .block_on(async { serve_remote_browsers(&directory) })
            .unwrap()
            .expect("no other Daemon serves this config root");
        let (sender, connections) = std_mpsc::channel();
        runtime.spawn(accept(served, sender));
        Self {
            connections,
            _runtime: runtime,
        }
    }

    fn connection(&self) -> Connection {
        self.connections
            .recv_timeout(MESSAGE_TIMEOUT)
            .expect("the Tick did not connect in time")
    }

    /// The Tick's next connection, which lists the browsers.
    fn list(&self) -> Connection {
        let connection = self.connection();
        assert_eq!(connection.purpose, json!({"type": "browsers"}));
        connection
    }

    /// The Tick's next connection, to the browser `browser`, which the Daemon confirms.
    fn browser(&self, browser: &Value) -> Connection {
        let connection = self.connection();
        assert_eq!(
            connection.purpose,
            json!({"type": "browser", "id": browser["id"]})
        );
        let mut who = browser.clone();
        who["type"] = json!("browser");
        connection.send(who);
        connection
    }

    fn assert_no_connection(&self) {
        assert!(self.connections.recv_timeout(QUIET_TIME).is_err());
    }
}

/// Hands on each connection with its first message. As the Daemon does, it serves only programs
/// that are known in the directory.
async fn accept(served: ServedSocket, connections: std_mpsc::Sender<Connection>) {
    loop {
        let stream = served.accept().await.unwrap();
        assert!(peer::is_known(served.directory(), &stream).unwrap());
        let (mut reader, mut writer) = stream.into_split();
        let (outbound, mut queued) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Some(message) = queued.recv().await {
                let bytes = serde_json::to_vec(&message).unwrap();
                if frame::write(&mut writer, &bytes, frame::FROM_EXTENSION_MAX_BYTES)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        let connections = connections.clone();
        tokio::spawn(async move {
            let (sender, messages) = std_mpsc::channel();
            let mut first = Some((messages, outbound));
            while let Ok(Some(bytes)) =
                frame::read(&mut reader, frame::TO_EXTENSION_MAX_BYTES).await
            {
                let message: Value = serde_json::from_slice(&bytes).unwrap();
                let handed = match first.take() {
                    Some((messages, outbound)) => connections
                        .send(Connection {
                            purpose: message,
                            messages,
                            outbound,
                        })
                        .is_ok(),
                    None => sender.send(message).is_ok(),
                };
                if !handed {
                    return;
                }
            }
        });
    }
}

fn socket_directory(home: &Path) -> PathBuf {
    remote_browsers_directory(&home.join(".tickloop")).unwrap()
}

/// A home directory of its own, whose Daemon's directory goes with it.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn sockets(&self) -> PathBuf {
        self.path().join("s")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(socket_directory(self.path()));
    }
}

fn listed(id: &str, computer: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "product": "Chrome", "computer": computer, "extension_version": EXTENSION_VERSION})
}

fn list(browsers: &[Value]) -> Value {
    json!({"type": "browsers", "account": {"id": "u_1", "name": "Ada"}, "browsers": browsers})
}

fn absent(reason: &str) -> Value {
    json!({"type": "browsers", "reason": reason, "browsers": []})
}

/// Calls the Tick's `tool`, prepared with the catalog of now.
fn call(child: &mut Child, frames: &std_mpsc::Receiver<Value>, id: u64, tool: &str, args: Value) {
    let revision = describe(child, frames, 1000 + id)["revision"].clone();
    request(
        child,
        id,
        "tick/call",
        json!({"tool": tool, "args": args, "revision": revision}),
    );
}

fn answer(frames: &std_mpsc::Receiver<Value>, id: u64) -> Value {
    frame_where(frames, |frame| frame["id"] == id)
}

#[test]
fn pty_a_browser_on_another_computer_serves_the_session_and_nothing_is_sent_twice_when_it_is_lost()
{
    let home = Home::new();
    let daemon = Daemon::start(home.path());
    let session = "hosted:afar";
    let (mut child, _tty, frames, _) =
        hosted_browser(home.path(), &home.sockets(), session, "ticks");
    let desk = listed("desk", "studio", "Work");
    let browsers = daemon.list();
    browsers.send(absent("connecting"));
    browsers.send(list(std::slice::from_ref(&desk)));
    let browser = daemon.browser(&desk);
    browser.open_session(session);
    let connected = update_where(&frames, "connected");
    assert_eq!(
        connected["params"]["data"]["browser"],
        json!({"id": "desk", "label": "studio · Chrome · Work", "other_computer": true})
    );

    call(&mut child, &frames, 1, "read_page", json!({"tab_id": 4}));
    let relayed = browser.receive();
    assert_eq!(relayed["tool"], "read_page");
    browser.send(json!({"type": "result", "id": relayed["id"], "ok": true, "result": "- main"}));
    assert_eq!(answer(&frames, 1)["result"], "- main");

    // The link is lost under a change: the Daemon says so for the call and closes the connection.
    call(&mut child, &frames, 2, "computer", json!({"tab_id": 4}));
    let relayed = browser.receive();
    assert_eq!(relayed["tool"], "computer");
    browsers.send(list(&[]));
    browser.send(json!({"type": "result", "id": relayed["id"], "ok": false, "error": {"code": "outcome_unknown", "message": "the connection was lost"}}));
    drop(browser);
    assert_eq!(
        answer(&frames, 2)["error"]["data"]["code"],
        "outcome_unknown"
    );
    daemon.assert_no_connection();

    // It is back: the session opens again, and only that.
    browsers.send(list(std::slice::from_ref(&desk)));
    let browser = daemon.browser(&desk);
    browser.open_session(session);
    update_where(&frames, "connected");
    assert_eq!(
        browser.messages.recv_timeout(QUIET_TIME),
        Err(std_mpsc::RecvTimeoutError::Timeout)
    );
    stop(&mut child);
    browser.assert_closed();
    browsers.assert_closed();
}

#[test]
fn pty_a_call_refused_after_a_change_of_computer_stays_with_the_old_session() {
    let home = Home::new();
    let daemon = Daemon::start(home.path());
    let session = "hosted:copy";
    let (mut child, _tty, frames, _) =
        hosted_browser(home.path(), &home.sockets(), session, "ticks");
    let desk = listed("desk", "studio", "Work");
    let browsers = daemon.list();
    browsers.send(list(std::slice::from_ref(&desk)));
    let browser = daemon.browser(&desk);
    browser.open_session(session);
    update_where(&frames, "connected");

    call(&mut child, &frames, 1, "computer", json!({"tab_id": 4}));
    let relayed = browser.receive();
    assert_eq!(relayed["tool"], "computer");
    let mut copy = listed("desk", "laptop", "Work");
    browsers.send(list(std::slice::from_ref(&copy)));
    browser.send(json!({"type":"result","id":relayed["id"],"ok":false,
        "error":{"code":"not_linked","message":"The browser changed computers.","not_run":true}}));
    assert_eq!(
        answer(&frames, 1)["error"]["data"],
        json!({"code":"not_linked","not_run":true})
    );
    copy["type"] = json!("browser");
    browser.send(copy);
    let lost = update_where(&frames, "lost");
    assert_eq!(
        lost["params"]["data"]["browser"]["label"],
        "studio · Chrome · Work"
    );
    browser.assert_closed();
    daemon.assert_no_connection();
    stop(&mut child);
    browsers.assert_closed();
}

#[test]
fn pty_a_daemon_that_restarts_or_starts_late_is_found() {
    let home = Home::new();
    let session = "hosted:late";
    let root = home.path().join(".tickloop");
    let first = home.path().join("first");
    std::fs::create_dir(&first).unwrap();
    std::os::unix::fs::symlink(first, &root).unwrap();
    // Without a Daemon that serves the list, the Tick waits as ever.
    let (mut child, _tty, frames, _) =
        hosted_browser(home.path(), &home.sockets(), session, "ticks");
    let waiting = update_where(&frames, "waiting");
    assert!(waiting["params"]["data"].get("other_computers").is_none());
    call(
        &mut child,
        &frames,
        1,
        "browsers",
        json!({"other_computers": true}),
    );
    let listed_none = answer(&frames, 1)["result"].clone();
    assert_eq!(listed_none["browsers"], json!([]));
    let note = listed_none["other_computers"].as_str().unwrap();
    assert!(note.contains("earlier version"), "{note}");
    let before = socket_directory(home.path());
    assert!(!before.exists());

    // Change the resolved directory without changing the machine's runtime directory.
    let second = home.path().join("second");
    std::fs::create_dir(&second).unwrap();
    let replacement = home.path().join("replacement");
    std::os::unix::fs::symlink(second, &replacement).unwrap();
    std::fs::rename(replacement, root).unwrap();
    assert_ne!(socket_directory(home.path()), before);

    let desk = listed("desk", "studio", "Work");
    for _ in 0..2 {
        let daemon = Daemon::start(home.path());
        let browsers = daemon.list();
        browsers.send(list(std::slice::from_ref(&desk)));
        let browser = daemon.browser(&desk);
        browser.open_session(session);
        update_where(&frames, "connected");
        drop((browser, browsers, daemon));
        update_where(&frames, "lost");
    }
    stop(&mut child);
}

#[test]
fn pty_a_browser_here_and_those_elsewhere_are_listed_together_and_only_the_chosen_one_is_used() {
    let home = Home::new();
    let daemon = Daemon::start(home.path());
    let sockets = home.sockets();
    let here = named_browser(home.path(), &sockets, "here", "Work");
    let session = "hosted:mixed";
    let (mut child, _tty, frames, _) = hosted_browser(home.path(), &sockets, session, "ticks");
    assert_eq!(here.receive()["type"], "session_opened");
    let connected = update_where(&frames, "connected");
    // The browser here serves, so nothing is asked of the Daemon until the Agent asks.
    daemon.assert_no_connection();
    call(&mut child, &frames, 1, "browsers", json!({}));
    let browsers = daemon.list();
    let label = connected["params"]["data"]["browser"]["label"].clone();
    let (computer, _) = label.as_str().unwrap().split_once(" · ").unwrap();
    let desk = listed("desk", "studio", "Work");
    // The one here, which its account lists too.
    let here_too = listed("here", computer, "Work");
    browsers.send(list(&[
        desk.clone(),
        listed("den", "studio", "Home"),
        here_too,
        listed("lap", "laptop", "Work"),
        listed("bag", "laptop", "Home"),
    ]));
    let all = answer(&frames, 1)["result"]["browsers"].clone();
    let ids: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|browser| browser["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["here", "bag", "lap", "den", "desk"]);
    assert!(all[0].get("other_computer").is_none());
    assert_eq!(all[4]["other_computer"], true);

    call(
        &mut child,
        &frames,
        2,
        "use_browser",
        json!({"browser": "desk", "label": "studio · Chrome · Work"}),
    );
    let browser = daemon.browser(&desk);
    browser.open_session(session);
    assert_eq!(answer(&frames, 2)["result"]["browser"]["id"], "desk");
    assert_eq!(here.receive()["type"], "session_closed");

    // It leaves: neither the one here nor another one elsewhere is taken.
    browsers.send(list(&[listed("lap", "laptop", "Work")]));
    drop(browser);
    update_where(&frames, "lost");
    daemon.assert_no_connection();
    assert_quiet(&here);
    stop(&mut child);
    assert!(here.disconnect().success());
}

#[test]
fn pty_a_link_taken_over_is_left_alone_until_the_user_wants_it_back() {
    let home = Home::new();
    let daemon = Daemon::start(home.path());
    let (mut child, _tty, frames, _) =
        hosted_browser(home.path(), &home.sockets(), "hosted:taken", "ticks");
    let browsers = daemon.list();
    browsers.send(absent("taken_over"));
    let told = frame_where(&frames, |frame| {
        frame["params"]["data"]["other_computers"].is_string()
    });
    assert_eq!(told["params"]["data"]["connection"], "waiting");
    daemon.assert_no_connection();

    call(
        &mut child,
        &frames,
        1,
        "browsers",
        json!({"other_computers": true}),
    );
    let again = daemon.list();
    browsers.assert_closed();
    again.send(absent("signed_out"));
    let note = answer(&frames, 1)["result"]["other_computers"].clone();
    assert!(note.as_str().unwrap().contains("/login"), "{note}");
    stop(&mut child);
}
