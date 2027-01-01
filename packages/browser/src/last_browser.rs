//! The browser the user chose last, kept in `browser/last-browser.json` in Tickloop's config root for
//! the Ticks opened later. Only the user's choice writes it.

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{PACKAGE, relay::Identity};

const FILE_NAME: &str = "last-browser.json";

#[derive(Deserialize, Serialize)]
struct Choice {
    #[serde(flatten)]
    browser: Identity,
    /// It was on another computer when it was chosen.
    #[serde(default)]
    is_remote: bool,
}

#[derive(Default)]
pub struct LastBrowser {
    /// None when the user has no config root.
    file: Option<PathBuf>,
    choice: Option<Choice>,
}

impl LastBrowser {
    /// The choice kept in `config_root`; none when there is no file, or none that can be read.
    pub fn load(config_root: Option<&Path>) -> Self {
        let file = config_root.map(|root| root.join(PACKAGE).join(FILE_NAME));
        let choice = file
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Self { file, choice }
    }

    pub fn browser(&self) -> Option<&Identity> {
        self.choice.as_ref().map(|choice| &choice.browser)
    }

    /// Whether the browser was on another computer, where it is looked for again.
    pub fn is_remote(&self) -> bool {
        self.choice.as_ref().is_some_and(|choice| choice.is_remote)
    }

    /// Takes `browser` as the user's choice. It holds for this Tick also when it cannot be written.
    pub fn choose(&mut self, browser: &Identity, is_remote: bool) -> io::Result<()> {
        let choice = &*self.choice.insert(Choice {
            browser: browser.clone(),
            is_remote,
        });
        let file = self
            .file
            .as_deref()
            .ok_or_else(|| io::Error::other("this user has no config directory"))?;
        let directory = file.parent().expect("the file has a directory");
        std::fs::create_dir_all(directory)?;
        // Renamed into place, so a Tick that starts now reads a whole file.
        let written = directory.join(format!("{FILE_NAME}.{}", std::process::id()));
        std::fs::write(
            &written,
            serde_json::to_vec(choice).expect("JSON serializes"),
        )?;
        std::fs::rename(&written, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn browser(id: &str, computer: Option<&str>) -> Identity {
        Identity {
            id: id.to_owned(),
            computer: computer.map(str::to_owned),
        }
    }

    #[test]
    fn a_choice_is_kept_for_the_ticks_opened_later() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().join("config");
        let mut last = LastBrowser::load(Some(&root));
        assert_eq!(last.browser(), None);
        // Looking writes nothing.
        assert!(!root.exists());
        last.choose(&browser("b1", None), false).unwrap();
        assert!(!LastBrowser::load(Some(&root)).is_remote());
        let chosen = browser("b2", Some("studio"));
        last.choose(&chosen, true).unwrap();
        let later = LastBrowser::load(Some(&root));
        assert_eq!((later.browser(), later.is_remote()), (Some(&chosen), true));
        let directory = root.join("browser");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);

        // As an earlier version wrote it.
        std::fs::write(directory.join(FILE_NAME), r#"{"id":"b3"}"#).unwrap();
        let earlier = LastBrowser::load(Some(&root));
        let chosen = browser("b3", None);
        assert_eq!(
            (earlier.browser(), earlier.is_remote()),
            (Some(&chosen), false)
        );

        std::fs::write(directory.join(FILE_NAME), "[]").unwrap();
        assert_eq!(LastBrowser::load(Some(&root)).browser(), None);
    }

    #[test]
    fn a_choice_that_cannot_be_written_still_holds_for_this_tick() {
        let mut last = LastBrowser::load(None);
        let chosen = browser("b1", None);
        assert!(last.choose(&chosen, false).is_err());
        assert_eq!(last.browser(), Some(&chosen));
    }
}
