//! Presse-papiers texte.

use anyhow::Result;

pub struct Clipboard {
    inner: arboard::Clipboard,
    watch: crate::imp::ClipboardWatch,
}

impl Clipboard {
    pub fn new() -> Result<Self> {
        Ok(Self { inner: arboard::Clipboard::new()?, watch: crate::imp::ClipboardWatch::new()? })
    }

    /// Texte copié depuis le dernier appel, s'il y en a. Interroge un simple compteur du système :
    /// peut être appelé souvent.
    pub fn poll(&mut self) -> Option<String> {
        if !self.watch.changed() {
            return None;
        }
        self.inner.get_text().ok()
    }

    pub fn set(&mut self, text: &str) -> Result<()> {
        self.inner.set_text(text)?;
        Ok(())
    }
}
