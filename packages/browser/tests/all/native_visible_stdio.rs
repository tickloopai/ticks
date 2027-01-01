#![cfg(unix)]

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::FromRawFd,
        unix::{fs::DirBuilderExt, net::UnixListener, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tick_browser::EXTENSION_VERSION;

use crate::support::{Extension, UTF8_LOCALE};

const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const READ_INTERVAL: Duration = Duration::from_millis(10);
/// The size of the card's terminal.
const ROWS: u16 = 6;
const COLUMNS: u16 = 30;

/// `tick-browser browser` as its host launches it for the instance `instance`, in the directory
/// `<home>/<title>`: a Tick Instance with the protocol on stdin/stdout and its view on the
/// controlling terminal of a new session, which `screen` collects.
pub fn hosted_browser(
    home: &Path,
    socket_directory: &Path,
    instance: &str,
    title: &str,
) -> (Child, File, mpsc::Receiver<Value>, Arc<Mutex<Vec<u8>>>) {
    let directory = home.join(title);
    std::fs::create_dir_all(&directory).unwrap();
    let (mut master, mut slave) = (0, 0);
    let mut size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        },
        0
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_tick-browser"));
    command
        .args(["--language", "en", "browser", "--socket-dir"])
        .arg(socket_directory)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TICKLOOP_INSTANCE_ID", instance)
        .current_dir(&directory)
        .env("LANG", UTF8_LOCALE)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::dup2(slave, libc::STDERR_FILENO);
            if slave > libc::STDERR_FILENO {
                libc::close(slave);
            }
            libc::close(master);
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    unsafe {
        libc::close(slave);
    }
    let tty = unsafe { File::from_raw_fd(master) };
    let mut terminal = tty.try_clone().unwrap();
    let screen = Arc::new(Mutex::new(Vec::new()));
    let drawn = Arc::clone(&screen);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(length) = terminal.read(&mut chunk) {
            if length == 0 {
                break;
            }
            drawn.lock().unwrap().extend_from_slice(&chunk[..length]);
        }
    });
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            sender
                .send(serde_json::from_str(&line).expect("stdout must contain JSON-RPC only"))
                .unwrap();
        }
    });
    (child, tty, receiver, screen)
}

pub fn frame_where(frames: &mpsc::Receiver<Value>, matches: impl Fn(&Value) -> bool) -> Value {
    loop {
        let frame = frames.recv_timeout(FRAME_TIMEOUT).unwrap();
        if matches(&frame) {
            return frame;
        }
    }
}

pub fn request(child: &mut Child, id: u64, method: &str, params: Value) {
    writeln!(
        child.stdin.as_mut().unwrap(),
        "{}",
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    )
    .unwrap();
}

// A read that sees the new state is also a barrier: the SDK writes any update for it first.
fn read_quietly(
    child: &mut Child,
    frames: &mpsc::Receiver<Value>,
    id: u64,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        request(child, id, "tick/read", json!({}));
        let frame = frames
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        assert_eq!(frame["id"], id, "unexpected notification: {frame}");
        let data = &frame["result"]["data"];
        if ready(data) {
            return data.clone();
        }
        assert!(Instant::now() < deadline, "last state: {data}");
        std::thread::sleep(READ_INTERVAL);
    }
}

pub fn describe(child: &mut Child, frames: &mpsc::Receiver<Value>, id: u64) -> Value {
    request(child, id, "tick/describe", json!({}));
    frame_where(frames, |frame| frame["id"] == id)["result"].clone()
}

/// Waits until what was written to the terminal `has` what a test looks for.
fn wait_for(written: &Mutex<Vec<u8>>, wanted: &str, has: impl Fn(&[u8]) -> bool) {
    let deadline = Instant::now() + FRAME_TIMEOUT;
    while Instant::now() < deadline {
        if has(&written.lock().unwrap()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let written = written.lock().unwrap();
    panic!(
        "the terminal never had {wanted:?}. Its screen:\n{}\nWritten to it: {:?}",
        terminal(&written).screen().contents(),
        String::from_utf8_lossy(&written)
    );
}

/// Waits until the Tick has written the control sequence `sequence`.
fn wait_for_sequence(written: &Mutex<Vec<u8>>, sequence: &str) {
    wait_for(written, sequence, |written| {
        String::from_utf8_lossy(written).contains(sequence)
    });
}

/// Waits until the terminal's screen shows `text`. Only the cells that changed are written, so the
/// text need not be in one piece in what was written.
fn wait_for_screen(written: &Mutex<Vec<u8>>, text: &str) {
    wait_for(written, text, |written| {
        terminal(written).screen().contents().contains(text)
    });
}

/// The terminal of [`hosted_browser`] once `written` was written to it.
fn terminal(written: &[u8]) -> vt100::Parser {
    let mut terminal = vt100::Parser::new(ROWS, COLUMNS, 0);
    terminal.process(written);
    terminal
}

fn wait_for_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
        panic!("tick-browser browser did not exit after SIGTERM");
    }
    assert!(child.wait().unwrap().success());
}

pub fn hello() -> Value {
    json!({
        "type": "hello",
        "protocol": 2,
        "extension_version": EXTENSION_VERSION,
        "catalog": [
            {"name": "read_page", "description": "Read a tab of the session's group.",
             "input_schema": {"type": "object", "properties": {"tab_id": {"type": "integer"}}, "required": ["tab_id"]},
             "mutates": false},
            {"name": "computer", "description": "Click or type in a tab of the session's group.",
             "input_schema": {"type": "object", "properties": {"tab_id": {"type": "integer"}, "action": {"type": "string"}}},
             "mutates": true}
        ]
    })
}

/// A browser whose extension says hello and is served.
fn browser(home: &Path, sockets: &Path) -> Extension {
    let mut extension = Extension::start(home, sockets);
    extension.send(&hello());
    extension.receive_welcome();
    extension
}

/// A browser named `name`, whose extension tells it by the id `id`.
pub fn named_browser(home: &Path, sockets: &Path, id: &str, name: &str) -> Extension {
    let mut extension = Extension::start(home, sockets);
    let mut hello = hello();
    hello["browser"] = json!({"id": id, "name": name, "product": "Chrome"});
    extension.send(&hello);
    extension.receive_welcome();
    extension
}

/// Nothing arrives at `extension` in the time a Tick needs to look for browsers twice.
pub fn assert_quiet(extension: &Extension) {
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(extension.try_receive(), None);
}

pub fn update_where(frames: &mpsc::Receiver<Value>, connection: &str) -> Value {
    frame_where(frames, |frame| {
        frame["method"] == "tick/update" && frame["params"]["data"]["connection"] == connection
    })
}

pub fn stop(child: &mut Child) {
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    wait_for_exit(child);
}

#[test]
fn a_hosted_browser_waits_for_the_browser_then_relays_through_the_native_host_and_waits_again() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(target_os = "macos")]
    let chrome = home
        .path()
        .join("Library/Application Support/Google/Chrome");
    #[cfg(not(target_os = "macos"))]
    let chrome = home.path().join(".config/google-chrome");
    std::fs::create_dir_all(&chrome).unwrap();
    let sockets = home.path().join("s");
    let session = "hosted:visible-browser";
    // The Tick opens before the browser.
    let (mut child, mut tty, frames, screen) =
        hosted_browser(home.path(), &sockets, session, "ticks");

    let waiting = frame_where(&frames, |frame| frame["method"] == "tick/update");
    assert_eq!(waiting["params"]["data"]["connection"], "waiting");
    let before = describe(&mut child, &frames, 1);
    assert_eq!(before["kind"], "browser");
    assert_eq!(before["tools"][0]["name"], "status");
    request(
        &mut child,
        2,
        "tick/call",
        json!({"tool": "status", "args": {}, "revision": before["revision"]}),
    );
    let status = frame_where(&frames, |frame| frame["id"] == 2)["result"].clone();
    assert_eq!(status["connection"], "waiting");
    assert_eq!(status["session"], session);
    assert_eq!(status["title"], "ticks");
    assert_eq!(status["registration"][0]["browser"], "Google Chrome");
    assert_eq!(status["registration"][0]["status"], "written");
    // Opening the Tick registered this program as the native host, for the configured extension only.
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(chrome.join("NativeMessagingHosts/ai.tickloop.browser.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        Path::new(manifest["path"].as_str().unwrap()),
        Path::new(env!("CARGO_BIN_EXE_tick-browser"))
            .canonicalize()
            .unwrap()
    );
    assert_eq!(
        manifest["allowed_origins"],
        json!(["chrome-extension://phamnhcllaeigpghejaebpihbmfnbcln/"])
    );
    // The Tick serves no socket of its own.
    assert!(!sockets.join("tick.sock").exists());
    wait_for_screen(&screen, "Waiting for the browser");
    // The card tells the host how many rows its content needs.
    wait_for_sequence(&screen, "\x1b]7777;tickloop;rows=");
    // The keys that move between cards are handed on to the host.
    wait_for_sequence(&screen, "\x1b]7777;tickloop;bubble=on\x07");
    tty.write_all(b"\x1b[A\t").unwrap();
    wait_for_sequence(&screen, "\x1b]7777;tickloop;key=up\x07");
    wait_for_sequence(&screen, "\x1b]7777;tickloop;key=tab\x07");

    // The browser opens: its native host serves, and the Tick opens its session there.
    let mut extension = named_browser(home.path(), &sockets, "b1", "Work");
    assert_eq!(
        extension.receive(),
        json!({"type": "session_opened", "session": session, "title": "ticks"})
    );
    extension.send(&json!({"type": "update", "session": session, "state": {
        "tabs": [{"id": 4, "title": "Example Domain", "url": "https://example.com/", "active": true}]
    }}));
    let connected = update_where(&frames, "connected");
    let current = read_quietly(&mut child, &frames, 8, |data| {
        data["tabs"][0]["title"] == "Example Domain"
    });
    assert_eq!(current["tabs"][0]["id"], 4);
    assert_eq!(connected["params"]["data"]["connection"], "connected");
    assert_eq!(
        connected["params"]["data"]["extension_version"],
        EXTENSION_VERSION
    );
    let served = describe(&mut child, &frames, 3);
    let names: Vec<_> = served["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "read_page",
            "computer",
            "browsers",
            "use_browser",
            "show_browser"
        ]
    );
    assert_ne!(served["revision"], before["revision"]);
    wait_for_screen(&screen, "Example Domain");
    // A click on the tab's row, the first inside the frame, shows it in the browser.
    tty.write_all(b"\x1b[<0;3;2M\x1b[<0;3;2m").unwrap();
    assert_eq!(
        extension.receive(),
        json!({"type": "show_tab", "session": session, "tab_id": 4})
    );

    // A call goes to the extension with the session, and its result comes back.
    request(
        &mut child,
        4,
        "tick/call",
        json!({"tool": "read_page", "args": {"tab_id": 4}, "revision": served["revision"]}),
    );
    let call = extension.receive_where(|message| message["type"] == "call");
    assert_eq!(call["session"], session);
    assert_eq!(call["tool"], "read_page");
    assert_eq!(call["args"], json!({"tab_id": 4}));
    extension.send(&json!({"type": "result", "session": session, "id": call["id"], "ok": true, "result": "- heading \"Example Domain\""}));
    let answer = frame_where(&frames, |frame| frame["id"] == 4);
    assert_eq!(answer["result"], "- heading \"Example Domain\"");

    // The extension reports the user navigating; the Agent is told.
    extension.send(&json!({"type": "update", "session": session, "state": {
        "tabs": [{"id": 4, "title": "IANA", "url": "https://www.iana.org/", "active": true}],
        "last_event": "At 14:03:22 the user navigated tab 4 to https://www.iana.org/"
    }}));
    let navigated = frame_where(&frames, |frame| {
        frame["method"] == "tick/update" && frame["params"]["data"]["tabs"][0]["title"] == "IANA"
    });
    assert_eq!(
        navigated["params"]["data"]["last_event"],
        "At 14:03:22 the user navigated tab 4 to https://www.iana.org/"
    );
    assert!(
        navigated["params"]["seq"].as_u64().unwrap() > connected["params"]["seq"].as_u64().unwrap()
    );

    // A change the extension never answers: the browser closes, and the outcome is reported
    // unknown.
    request(
        &mut child,
        5,
        "tick/call",
        json!({"tool": "computer", "args": {"tab_id": 4, "action": "left_click"}, "revision": served["revision"]}),
    );
    extension.receive_where(|message| message["type"] == "call" && message["tool"] == "computer");
    assert!(extension.disconnect().success());
    // The stream writes the newest update ahead of the answers queued with it, so either comes first.
    let (mut unknown, mut gone) = (None, None);
    while unknown.is_none() || gone.is_none() {
        let frame = frames.recv_timeout(FRAME_TIMEOUT).unwrap();
        if frame["id"] == 5 {
            unknown = Some(frame);
        } else if frame["method"] == "tick/update"
            && frame["params"]["data"]["connection"] == "lost"
        {
            gone = Some(frame);
        }
    }
    let (unknown, gone) = (unknown.unwrap(), gone.unwrap());
    assert_eq!(unknown["error"]["code"], -32000);
    assert_eq!(unknown["error"]["data"]["code"], "outcome_unknown");
    assert!(gone["params"]["data"].get("tabs").is_none());
    // A call prepared against the extension's catalog is refused unrun.
    request(
        &mut child,
        6,
        "tick/call",
        json!({"tool": "read_page", "args": {"tab_id": 4}, "revision": served["revision"]}),
    );
    assert_eq!(
        frame_where(&frames, |frame| frame["id"] == 6)["error"]["code"],
        -32004
    );
    assert_eq!(
        describe(&mut child, &frames, 7)["revision"],
        before["revision"]
    );
    assert!(!sockets.join("tick.sock").exists());

    // The browser opens again: the Tick, still running, opens its session there again.
    let extension = named_browser(home.path(), &sockets, "b1", "Work");
    assert_eq!(extension.receive()["type"], "session_opened");
    update_where(&frames, "connected");
    assert_eq!(
        describe(&mut child, &frames, 8)["revision"],
        served["revision"]
    );

    // The Tick exits: its session closes in the browser, which keeps serving.
    stop(&mut child);
    assert_eq!(
        extension.receive(),
        json!({"type": "session_closed", "session": session})
    );
    assert!(sockets.join("tick.sock").exists());
    assert!(extension.disconnect().success());
    assert!(!sockets.join("tick.sock").exists());
}

#[test]
fn a_call_opens_a_tab_quietly_but_the_users_step_tab_close_and_disconnect_reach_the_agent() {
    let home = tempfile::tempdir().unwrap();
    let sockets = home.path().join("s");
    let session = "hosted:quiet";
    let mut extension = Extension::start(home.path(), &sockets);
    let mut catalog = hello();
    catalog["browser"] = json!({"id":"work","name":"Work","product":"Chrome"});
    catalog["catalog"] = json!([
        {"name":"tabs_manage", "description":"Open a tab.", "mutates":true,
         "input_schema":{"type":"object","properties":{"action":{"type":"string"}},"required":["action"]}},
        {"name":"leave_to_user", "description":"Leave a step to the user.", "mutates":false,
         "input_schema":{"type":"object","properties":{"tab_id":{"type":"integer"},"step":{"type":"string"}},"required":["tab_id","step"]}}
    ]);
    extension.send(&catalog);
    extension.receive_welcome();
    let (mut child, _tty, frames, screen) = hosted_browser(home.path(), &sockets, session, "ticks");
    assert_eq!(extension.receive()["session"], session);
    let connected = update_where(&frames, "connected");
    let revision = describe(&mut child, &frames, 1)["revision"].clone();
    request(
        &mut child,
        2,
        "tick/call",
        json!({"tool":"tabs_manage","args":{"action":"create"},"revision":revision}),
    );
    let call = extension.receive_where(|message| message["type"] == "call");
    assert_eq!(call["tool"], "tabs_manage");
    extension.send(&json!({"type":"result","session":session,"id":call["id"],"ok":true,"result":"Opened tab 4"}));
    assert_eq!(
        frame_where(&frames, |frame| frame["id"] == 2)["result"],
        "Opened tab 4"
    );

    let mut state =
        json!({"tabs":[{"id":4,"title":"Shop","url":"https://shop.example/","active":true}]});
    extension.send(&json!({"type":"update","session":session,"state":state}));
    wait_for_screen(&screen, "Shop");
    let data = read_quietly(&mut child, &frames, 3, |data| data["tabs"][0]["id"] == 4);
    assert_eq!(data["tabs"], state["tabs"]);

    state["tabs"][0]["title"] = json!("Checkout");
    state["tabs"][0]["url"] = json!("https://shop.example/cart");
    extension.send(&json!({"type":"update","session":session,"state":state}));
    let page = read_quietly(&mut child, &frames, 4, |data| {
        data["tabs"][0]["title"] == "Checkout"
    });
    assert_eq!(page["tabs"], state["tabs"]);

    // The call can return before the extension reports the step.
    request(
        &mut child,
        5,
        "tick/call",
        json!({"tool":"leave_to_user","args":{"tab_id":4,"step":"Pay"},"revision":revision}),
    );
    let leave = extension.receive_where(|message| message["type"] == "call");
    assert_eq!(leave["tool"], "leave_to_user");
    extension.send(&json!({"type":"result","session":session,"id":leave["id"],"ok":true,"result":"Left to user"}));
    assert_eq!(
        frames.recv_timeout(FRAME_TIMEOUT).unwrap()["result"],
        "Left to user"
    );
    state["pending"] = json!([{"id":"s1","kind":"user_step","summary":"Pay","tab_id":4}]);
    extension.send(&json!({"type":"update","session":session,"state":state}));
    let data = read_quietly(&mut child, &frames, 6, |data| {
        data["pending"][0]["id"] == "s1"
    });
    assert_eq!(data["tabs"], state["tabs"]);

    state["last_event"] = json!("At 14:05:10 the user acted in tab 4");
    extension.send(&json!({"type":"update","session":session,"state":state}));
    let acted = update_where(&frames, "connected");
    assert_eq!(
        acted["params"]["seq"].as_u64(),
        connected["params"]["seq"].as_u64().map(|seq| seq + 1),
        "the quiet changes before it leave no gap"
    );
    assert_eq!(acted["params"]["data"]["pending"], state["pending"]);
    assert_eq!(acted["params"]["data"]["last_event"], state["last_event"]);

    state["pending"] = json!([]);
    extension.send(&json!({"type":"update","session":session,"state":state}));
    let done = update_where(&frames, "connected");
    assert_eq!(done["params"]["data"]["pending"], json!([]));
    assert_eq!(done["params"]["data"]["tabs"], state["tabs"]);

    extension.send(&json!({"type":"update","session":session,"state":{"tabs":[],"last_event":"At 14:06:41 the user closed tab 4"}}));
    let closed = update_where(&frames, "connected");
    assert_eq!(
        closed["params"]["data"]["last_event"],
        "At 14:06:41 the user closed tab 4"
    );
    assert_eq!(closed["params"]["data"]["tabs"], json!([]));
    assert!(extension.disconnect().success());
    update_where(&frames, "lost");
    stop(&mut child);
}

#[test]
fn two_sessions_use_one_browser_at_once() {
    let home = tempfile::tempdir().unwrap();
    let sockets = home.path().join("s");
    let mut extension = browser(home.path(), &sockets);
    let (mut first, _first_tty, first_frames, _) =
        hosted_browser(home.path(), &sockets, "hosted:first", "ticks");
    let (mut second, _second_tty, second_frames, _) =
        hosted_browser(home.path(), &sockets, "hosted:second", "docs");
    let mut opened = vec![extension.receive(), extension.receive()];
    opened.sort_by_key(|message| message["session"].as_str().map(str::to_owned));
    assert_eq!(
        opened,
        [
            json!({"type": "session_opened", "session": "hosted:first", "title": "ticks"}),
            json!({"type": "session_opened", "session": "hosted:second", "title": "docs"}),
        ]
    );
    update_where(&first_frames, "connected");
    update_where(&second_frames, "connected");
    let revision = describe(&mut first, &first_frames, 1)["revision"].clone();
    assert_eq!(
        describe(&mut second, &second_frames, 1)["revision"],
        revision
    );

    // Each session's state and results reach only its own Tick.
    for (session, title) in [("hosted:first", "First"), ("hosted:second", "Second")] {
        extension.send(&json!({"type": "update", "session": session, "state": {
            "tabs": [{"id": 1, "title": title, "url": "https://example.com/", "active": true}]
        }}));
    }
    for (child, frames, title) in [
        (&mut first, &first_frames, "First"),
        (&mut second, &second_frames, "Second"),
    ] {
        let data = read_quietly(child, frames, 5, |data| data["tabs"][0]["title"] == title);
        assert_eq!(data["tabs"][0]["id"], 1);
    }
    for (child, id) in [(&mut first, 2), (&mut second, 3)] {
        request(
            child,
            id,
            "tick/call",
            json!({"tool": "read_page", "args": {"tab_id": 1}, "revision": revision}),
        );
    }
    let mut calls = vec![
        extension.receive_where(|message| message["type"] == "call"),
        extension.receive_where(|message| message["type"] == "call"),
    ];
    calls.sort_by_key(|message| message["session"].as_str().map(str::to_owned));
    for call in &calls {
        extension.send(&json!({"type": "result", "session": call["session"], "id": call["id"], "ok": true, "result": call["session"]}));
    }
    assert_eq!(
        frame_where(&first_frames, |frame| frame["id"] == 2)["result"],
        "hosted:first"
    );
    assert_eq!(
        frame_where(&second_frames, |frame| frame["id"] == 3)["result"],
        "hosted:second"
    );

    // One session closes; the other keeps the browser.
    stop(&mut first);
    assert_eq!(
        extension.receive(),
        json!({"type": "session_closed", "session": "hosted:first"})
    );
    request(
        &mut second,
        4,
        "tick/call",
        json!({"tool": "read_page", "args": {"tab_id": 1}, "revision": revision}),
    );
    let call = extension.receive_where(|message| message["type"] == "call");
    assert_eq!(call["session"], "hosted:second");
    extension.send(&json!({"type": "result", "session": "hosted:second", "id": call["id"], "ok": true, "result": "still here"}));
    assert_eq!(
        frame_where(&second_frames, |frame| frame["id"] == 4)["result"],
        "still here"
    );
    stop(&mut second);
    assert!(extension.disconnect().success());
}

#[test]
fn the_chats_title_reaches_the_browser_and_the_card_names_the_session_as_the_browser_does() {
    let home = tempfile::tempdir().unwrap();
    let sockets = home.path().join("s");
    let session = "hosted:titled";
    let (mut child, _tty, frames, screen) = hosted_browser(home.path(), &sockets, session, "ticks");
    update_where(&frames, "waiting");

    // Tickloop tells the Tick its Chat's title before any browser serves; the Tick takes it.
    request(
        &mut child,
        1,
        "tick/chat",
        json!({"title": "Fix the login page"}),
    );
    assert_eq!(
        frame_where(&frames, |frame| frame["id"] == 1),
        json!({"jsonrpc": "2.0", "id": 1, "result": {}})
    );
    // Other host requests it does not know are still refused, as every Tick does.
    request(&mut child, 2, "tick/unknown", json!({}));
    assert_eq!(
        frame_where(&frames, |frame| frame["id"] == 2)["error"]["code"],
        -32601
    );

    // The browser opens: the session opens with the title, and a new one follows at once.
    let mut extension = browser(home.path(), &sockets);
    assert_eq!(
        extension.receive(),
        json!({"type": "session_opened", "session": session, "title": "ticks", "chat_title": "Fix the login page"})
    );
    update_where(&frames, "connected");
    request(
        &mut child,
        3,
        "tick/chat",
        json!({"title": "Fix the login redirect", "waiting": {"calls": 1}}),
    );
    frame_where(&frames, |frame| frame["id"] == 3);
    assert_eq!(
        extension.receive_where(|message| message["type"] == "chat_title"),
        json!({"type": "chat_title", "session": session, "chat_title": "Fix the login redirect"})
    );
    assert_eq!(
        extension.receive(),
        json!({"type": "waiting", "session": session, "where": "Tickloop Code"})
    );

    // The browser names the session; the card's title and the Tick's state use that name.
    extension.send(&json!({"type": "update", "session": session, "state": {
        "tabs": [{"id": 4, "title": "Login", "url": "https://example.com/login", "active": true}],
        "label": "Fix the login redirect",
        "group_color": "green",
    }}));
    let named = read_quietly(&mut child, &frames, 4, |data| data["label"].is_string());
    assert_eq!(named["label"], "Fix the login redirect");
    assert_eq!(named["group_color"], "green");
    wait_for_screen(&screen, "┌ ● Fix the login redirect ─");
    // The dot takes the group's color.
    wait_for(&screen, "a green dot", |written| {
        let terminal = terminal(written);
        let dot = terminal.screen().cell(0, 2).unwrap();
        dot.contents() == "●" && dot.fgcolor() == vt100::Color::Idx(2)
    });

    stop(&mut child);
    assert!(extension.disconnect().success());
}

#[test]
fn of_two_browsers_the_agent_uses_the_chosen_one_and_never_the_other_by_itself() {
    let home = tempfile::tempdir().unwrap();
    let sockets = home.path().join("s");
    let work = named_browser(home.path(), &sockets, "id-work", "Work");
    let personal = named_browser(home.path(), &sockets, "id-personal", "Personal");
    let (mut child, _tty, frames, screen) =
        hosted_browser(home.path(), &sockets, "hosted:one", "ticks");

    // Neither is taken: the user has to say which.
    let choose = update_where(&frames, "choose");
    let browsers = choose["params"]["data"]["browsers"].as_array().unwrap();
    assert_eq!(browsers.len(), 2);
    assert!(
        browsers[1]["label"]
            .as_str()
            .unwrap()
            .ends_with("Chrome · Personal")
    );
    wait_for_screen(&screen, "Choose a browser");
    let revision = describe(&mut child, &frames, 1)["revision"].clone();
    request(
        &mut child,
        2,
        "tick/call",
        json!({"tool": "use_browser", "args": {"browser": "id-personal", "label": browsers[1]["label"]}, "revision": revision}),
    );
    assert_eq!(personal.receive()["type"], "session_opened");
    let chosen = frame_where(&frames, |frame| frame["id"] == 2);
    assert_eq!(chosen["result"]["browser"]["id"], "id-personal", "{chosen}");
    assert_quiet(&work);

    // It closes: the Tick says so and stays away from the other one.
    assert!(personal.disconnect().success());
    let lost = update_where(&frames, "lost");
    assert_eq!(lost["params"]["data"]["browser"]["id"], "id-personal");
    assert_quiet(&work);

    // A Tick opened later takes the one chosen last, once it is there, and not the only one.
    let personal = named_browser(home.path(), &sockets, "id-personal", "Personal");
    assert_eq!(personal.receive()["session"], "hosted:one");
    let (mut later, _later_tty, later_frames, _) =
        hosted_browser(home.path(), &sockets, "hosted:two", "ticks");
    update_where(&later_frames, "connected");
    assert_eq!(personal.receive()["session"], "hosted:two");
    assert_quiet(&work);

    stop(&mut child);
    stop(&mut later);
    assert!(personal.disconnect().success());
    assert!(work.disconnect().success());
}

#[test]
fn a_host_that_was_running_before_an_update_deleted_its_program_still_works_with_a_new_tick() {
    let home = tempfile::tempdir().unwrap();
    let sockets = home.path().join("s");
    let package = home.path().join("package");
    std::fs::create_dir(&package).unwrap();
    let program = package.join("tick-browser");
    // Copied by another process: a program this one still had open for writing could not be run, and
    // a child another test starts meanwhile would keep it open.
    let copied = Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_tick-browser"))
        .arg(&program)
        .status()
        .unwrap();
    assert!(copied.success());
    let mut extension = Extension::start_program(&program, home.path(), &sockets);
    extension.send(&hello());
    extension.receive_welcome();

    // As Tickloop updates a package: the old directory is moved aside, then deleted.
    let aside = home.path().join("aside");
    std::fs::rename(&package, &aside).unwrap();
    std::fs::remove_dir_all(&aside).unwrap();

    let (mut child, _tty, frames, _) =
        hosted_browser(home.path(), &sockets, "hosted:updated", "ticks");
    update_where(&frames, "connected");
    assert_eq!(extension.receive()["type"], "session_opened");
    stop(&mut child);
    assert!(extension.disconnect().success());
}

#[test]
fn a_host_of_before_the_check_is_named_with_what_to_do_once() {
    let home = tempfile::tempdir().unwrap();
    let sockets = home.path().join("s");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&sockets)
        .unwrap();
    // This test's own program serves the socket, without an entry in the directory.
    let old = UnixListener::bind(sockets.join("tick.sock")).unwrap();
    let (mut child, _tty, frames, _) = hosted_browser(home.path(), &sockets, "hosted:new", "ticks");
    let refused = update_where(&frames, "refused");
    let error = refused["params"]["data"]["error"].as_str().unwrap();
    for part in [
        "Reload the Tickloop extension",
        "restart the browser, once",
        "the extension is installed",
    ] {
        assert!(error.contains(part), "{error}");
    }
    // The Tick sent it nothing.
    let (mut connection, _) = old.accept().unwrap();
    let mut received = Vec::new();
    connection.read_to_end(&mut received).unwrap();
    assert!(received.is_empty());

    // The browser restarts: its new host serves, and the Tick uses it.
    drop((old, connection));
    std::fs::remove_file(sockets.join("tick.sock")).unwrap();
    let extension = browser(home.path(), &sockets);
    update_where(&frames, "connected");
    assert_eq!(extension.receive()["type"], "session_opened");
    stop(&mut child);
    assert!(extension.disconnect().success());
}

#[test]
fn native_visible_mode_requires_a_controlling_tty() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tick-browser"))
        .args(["browser", "--socket-dir"])
        .arg(home.path().join("s"))
        .env("TICKLOOP_INSTANCE_ID", "hosted:without-tty")
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("controlling TTY"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
