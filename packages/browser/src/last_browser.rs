//! The browser the user chose last, kept in `browser/last-browser.json` in Tickloop's config root for
//! the Ticks opened later. Only the user's choice writes it.

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::PACKAGE;

const FILE_NAME: &str = "last-browser.json";

#[derive(Deserialize, Serialize)]
struct Choice {
    id: String,
}

#[derive(Default)]
pub struct LastBrowser {
    /// None when the user has no config root.
    file: Option<PathBuf>,
    id: Option<String>,
}

impl LastBrowser {
    /// The choice kept in `config_root`; none when there is no file, or none that can be read.
    pub fn load(config_root: Option<&Path>) -> Self {
        let file = config_root.map(|root| root.join(PACKAGE).join(FILE_NAME));
        let id = file
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice::<Choice>(&bytes).ok())
            .map(|choice| choice.id);
        Self { file, id }
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// Takes `id` as the user's choice. It holds for this Tick also when it cannot be written.
    pub fn choose(&mut self, id: &str) -> io::Result<()> {
        self.id = Some(id.to_owned());
        let file = self
            .file
            .as_deref()
            .ok_or_else(|| io::Error::other("this user has no config directory"))?;
        let directory = file.parent().expect("the file has a directory");
        std::fs::create_dir_all(directory)?;
        // Renamed into place, so a Tick that starts now reads a whole file.
        let written = directory.join(format!("{FILE_NAME}.{}", std::process::id()));
        let choice = Choice { id: id.to_owned() };
        std::fs::write(
            &written,
            serde_json::to_vec(&choice).expect("JSON serializes"),
        )?;
        std::fs::rename(&written, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_kept_for_the_ticks_opened_later() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().join("config");
        let mut last = LastBrowser::load(Some(&root));
        assert_eq!(last.id(), None);
        // Looking writes nothing.
        assert!(!root.exists());
        last.choose("b1").unwrap();
        last.choose("b2").unwrap();
        assert_eq!(LastBrowser::load(Some(&root)).id(), Some("b2"));
        let directory = root.join("browser");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);

        std::fs::write(directory.join(FILE_NAME), "[]").unwrap();
        assert_eq!(LastBrowser::load(Some(&root)).id(), None);
    }

    #[test]
    fn a_choice_that_cannot_be_written_still_holds_for_this_tick() {
        let mut last = LastBrowser::load(None);
        assert!(last.choose("b1").is_err());
        assert_eq!(last.id(), Some("b1"));
    }
}
