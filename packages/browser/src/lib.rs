//! The Browser Tick: the Agent's tab group in the user's own Chrome, Chromium or Edge, served by the
//! Tickloop browser extension. `tick-browser browser` is the Tick a host launches; Chrome launches
//! `tick-browser` itself as the native messaging host that relays between the extension and the Tick
//! over a local socket. `PROTOCOL.md` describes the relay.

pub mod catalog;
pub mod frame;
mod last_browser;
pub mod native_host;
mod peer;
pub mod registration;
pub mod relay;
pub mod socket;
pub mod tick;
mod view;
mod work;

/// The Tick package this program comes from.
pub const PACKAGE: &str = "browser";

/// The native messaging host name the extension connects to.
pub const HOST_NAME: &str = "ai.tickloop.browser";

/// The extensions allowed to start the native host: the development build's id today. Add the Chrome
/// Web Store id here once the extension is published.
pub const EXTENSION_IDS: &[&str] = &["phamnhcllaeigpghejaebpihbmfnbcln"];

/// The Chrome Web Store page the user installs the extension from. None until the extension is
/// published there (ticket 09, `.scratch/chrome-extension/issues/09-release.md` in tickloop-cloud);
/// until then the card and the hint tell the development build's way, [`DEVELOPMENT_INSTALL`].
pub const EXTENSION_STORE_URL: Option<&str> = None;

/// Where a development build of the extension is installed from: loaded unpacked, in Developer
/// mode.
pub const DEVELOPMENT_INSTALL: &str = "chrome://extensions (turn on Developer mode, choose Load unpacked and pick the extension's folder)";

/// The version of the extension this Tick expects, the one built with the tools and messages it
/// knows. An older one goes on working and is called outdated. tickloop-cloud's chain suite compares
/// it, as `status` reports it, with the extension it builds.
pub const EXTENSION_VERSION: &str = "0.2.0";

/// Whether `version` is an extension version older than [`EXTENSION_VERSION`]. What is no version,
/// as Chrome defines one, is not called outdated.
pub fn is_outdated(version: &str) -> bool {
    /// The numbers of a version, without the zeros at its end, which mean nothing.
    fn numbers(version: &str) -> Option<Vec<u32>> {
        let mut numbers = version
            .split('.')
            .map(|number| number.parse().ok())
            .collect::<Option<Vec<u32>>>()?;
        while numbers.last() == Some(&0) {
            numbers.pop();
        }
        Some(numbers)
    }
    numbers(version).is_some_and(|version| Some(version) < numbers(EXTENSION_VERSION))
}

/// The origin Chrome names an extension by, as `allowed_origins` lists it and as it passes it to the
/// native host.
pub fn extension_origin(id: &str) -> String {
    format!("chrome-extension://{id}/")
}

/// Whether `origin`, as Chrome passes it to the native host, is one of [`EXTENSION_IDS`].
pub fn is_allowed_origin(origin: &str) -> bool {
    EXTENSION_IDS
        .iter()
        .any(|id| extension_origin(id) == origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_older_version_is_outdated() {
        assert!(!is_outdated(EXTENSION_VERSION));
        for older in ["0.1.9", "0.1", "0.1.99.5", "0"] {
            assert!(is_outdated(older), "{older}");
        }
        for current in [
            format!("{EXTENSION_VERSION}.0"),
            format!("{EXTENSION_VERSION}.1"),
            "10.0.0".into(),
            "development".into(),
            String::new(),
        ] {
            assert!(!is_outdated(&current), "{current}");
        }
    }
}
