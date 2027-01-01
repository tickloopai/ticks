use std::{
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::UnixStream,
    },
    time::Duration,
};

use serde_json::json;
use tick_browser::socket::Client;

use crate::support::{EXTENSION_ORIGIN, Extension, read_message, run, tick_browser, write_message};

/// Connects to the first socket in `directory` as a Tick does. The host knows this program for as
/// long as the returned `Client` lives.
fn connect(directory: &std::path::Path) -> (Client, UnixStream) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut client = Client::new(directory.to_owned());
        let stream = client.connect(1).await.unwrap().into_std().unwrap();
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (client, stream)
    })
}

#[test]
fn the_host_serves_the_socket_once_its_extension_is_accepted_and_routes_a_session() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("s");
    let mut extension = Extension::start(root.path(), &directory);
    // Nothing is served before the extension's hello.
    std::thread::sleep(Duration::from_millis(200));
    assert!(UnixStream::connect(directory.join("tick.sock")).is_err());
    extension.send(&json!({"type": "hello", "protocol": 2, "extension_version": "0.2.0", "catalog": [], "anything": [1, 2],
        "browser": {"id": "b1", "product": "Chrome", "account": {"id": "u_1", "name": "Ada"}}}));
    extension.receive_welcome();
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&directory), 0o700);
    assert_eq!(mode(&directory.join("tick.sock")), 0o600);

    // A Tick connects and opens its session.
    let (_client, mut tick) = connect(&directory);
    let browser = read_message(&mut tick).unwrap();
    assert_eq!(browser["type"], "browser");
    assert_eq!(browser["extension_version"], "0.2.0");
    assert_eq!(browser["account"], json!({"id": "u_1", "name": "Ada"}));
    write_message(
        &mut tick,
        &json!({"type": "open", "protocol": 2, "session": "hosted:a", "title": "ticks"}),
    );
    assert_eq!(
        extension.receive(),
        json!({"type": "session_opened", "session": "hosted:a", "title": "ticks"})
    );
    assert_eq!(
        read_message(&mut tick).unwrap(),
        json!({"type": "hello", "extension_version": "0.2.0", "catalog": []})
    );
    write_message(
        &mut tick,
        &json!({"type": "call", "id": 1, "tool": "read_page", "args": {"tab_id": 4}}),
    );
    assert_eq!(
        extension.receive(),
        json!({"type": "call", "session": "hosted:a", "id": 1, "tool": "read_page", "args": {"tab_id": 4}})
    );
    extension.send(
        &json!({"type": "result", "session": "hosted:a", "id": 1, "ok": true, "result": "- main"}),
    );
    assert_eq!(
        read_message(&mut tick).unwrap(),
        json!({"type": "result", "id": 1, "ok": true, "result": "- main"})
    );

    // The Tick closes: its session closes.
    drop(tick);
    assert_eq!(
        extension.receive(),
        json!({"type": "session_closed", "session": "hosted:a"})
    );

    // The extension disconnects: Chrome closes the host's input, it exits, and the socket goes.
    assert!(extension.disconnect().success());
    assert!(!directory.join("tick.sock").exists());
}

#[test]
fn a_program_the_host_does_not_know_is_refused_and_reaches_nothing() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("s");
    let mut extension = Extension::start(root.path(), &directory);
    extension.send(
        &json!({"type": "hello", "protocol": 2, "extension_version": "0.2.0", "catalog": []}),
    );
    extension.receive_welcome();

    // This test's own program, which has no entry in the directory.
    let mut stranger = UnixStream::connect(directory.join("tick.sock")).unwrap();
    stranger
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let refused = read_message(&mut stranger).unwrap();
    assert_eq!(
        (&refused["type"], &refused["code"]),
        (&json!("refused"), &json!("peer"))
    );
    assert!(read_message(&mut stranger).is_none());
    // The extension heard nothing of it: the next it hears is a Tick the host knows.
    let (_client, mut tick) = connect(&directory);
    write_message(
        &mut tick,
        &json!({"type": "open", "protocol": 2, "session": "hosted:known", "title": "ticks"}),
    );
    assert_eq!(extension.receive()["session"], "hosted:known");
    assert!(extension.disconnect().success());
}

#[test]
fn the_host_serves_only_the_configured_extensions() {
    let home = tempfile::tempdir().unwrap();
    let (code, stdout, stderr) = run(tick_browser(home.path())
        .arg("chrome-extension://abcdefghijklmnopabcdefghijklmnop/")
        .arg("--socket-dir")
        .arg(home.path()));
    assert_eq!(code, 2, "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("is not an extension this host serves"),
        "{stderr}"
    );
    assert!(EXTENSION_ORIGIN.starts_with("chrome-extension://"));
}

#[test]
fn the_host_refuses_a_socket_directory_others_can_enter() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("open");
    std::fs::DirBuilder::new()
        .mode(0o777)
        .create(&directory)
        .unwrap();
    std::fs::set_permissions(
        &directory,
        std::os::unix::fs::PermissionsExt::from_mode(0o777),
    )
    .unwrap();
    let mut extension = Extension::start(root.path(), &directory);
    extension.send(
        &json!({"type": "hello", "protocol": 2, "extension_version": "0.2.0", "catalog": []}),
    );
    let refused = extension.receive();
    assert_eq!(refused["code"], "socket", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("grants group or other access"),
        "{refused}"
    );
    assert!(!directory.join("tick.sock").exists());
    assert!(extension.disconnect().success());
}
