//! Presse-papiers : texte, images et fichiers.

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use vifdesk_core::picture::Picture;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Text(String),
    Files(Vec<PathBuf>),
    Image(Arc<Picture>),
    /// Rien que l'on sache partager.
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
        Some(self.read())
    }

    pub fn read(&mut self) -> Item {
        self.files().or_else(|| self.text()).or_else(|| self.image()).unwrap_or(Item::Other)
    }

    fn text(&mut self) -> Option<Item> {
        // Le texte d'abord : un tableur donne aussi une image des cellules copiées.
        self.inner.get_text().ok().filter(|t| !t.is_empty()).map(Item::Text)
    }

    fn image(&mut self) -> Option<Item> {
        let i = self.inner.get_image().ok()?;
        let (width, height) = (i.width.try_into().ok()?, i.height.try_into().ok()?);
        Some(Item::Image(Arc::new(Picture { width, height, rgba: i.bytes.into_owned() })))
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
            Item::Image(p) => {
                let (width, height) = (p.width as usize, p.height as usize);
                self.inner.set_image(arboard::ImageData { width, height, bytes: (&p.rgba).into() })?
            }
            Item::Other => {}
        }
        Ok(())
    }
}
