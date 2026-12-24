//! Presse-papiers : texte et fichiers.

use anyhow::Result;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Text(String),
    Files(Vec<PathBuf>),
    /// Une image, ou rien.
    Other,
}

pub struct Clipboard {
    inner: arboard::Clipboard,
    watch: crate::imp::ClipboardWatch,
}

impl Clipboard {
    pub fn new() -> Result<Self> {
        Ok(Self { inner: arboard::Clipboard::new()?, watch: crate::imp::ClipboardWatch::new()? })
    }

    /// Contenu copié depuis le dernier appel, s'il y en a. Interroge un simple compteur du système :
    /// peut être appelé souvent.
    pub fn poll(&mut self) -> Option<Item> {
        if !self.watch.changed() {
            return None;
        }
        Some(self.files().unwrap_or_else(|| self.inner.get_text().map_or(Item::Other, Item::Text)))
    }

    /// Fichiers déjà copiés, même avant la création de cette valeur.
    pub fn files(&mut self) -> Option<Item> {
        self.inner.get().file_list().ok().filter(|f| !f.is_empty()).map(Item::Files)
    }

    pub fn set(&mut self, item: &Item) -> Result<()> {
        match item {
            Item::Text(t) => self.inner.set_text(t)?,
            #[cfg(windows)]
            Item::Files(f) => crate::imp::set_files(f)?,
            #[cfg(not(windows))]
            Item::Files(f) => self.inner.set().file_list(f)?,
            Item::Other => {}
        }
        Ok(())
    }
}
