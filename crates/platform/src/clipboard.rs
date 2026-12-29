//! Presse-papiers : texte, images et fichiers.

use anyhow::Result;
use arboard::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vifdesk_core::picture::Picture;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Text(String),
    Files(Vec<PathBuf>),
    Image(Arc<Picture>),
    /// Rien que l'on sache partager.
    Other,
}

/// Lectures, une par appel de [`Clipboard::poll`], avant de renoncer à un contenu qu'un autre programme retient. Sous Windows, un
/// seul programme à la fois ouvre le presse-papiers : ceux qui en gardent l'historique le font justement à chaque copie.
const READS: u32 = 12;
const WRITES: u32 = 30;
const PAUSE: Duration = Duration::from_millis(50);

pub struct Clipboard {
    inner: arboard::Clipboard,
    watch: crate::imp::ClipboardWatch,
    /// Lectures encore permises pour la dernière copie, zéro si elle est connue.
    left: u32,
}

impl Clipboard {
    pub fn new() -> Result<Self> {
        Ok(Self { inner: arboard::Clipboard::new()?, watch: crate::imp::ClipboardWatch::new()?, left: 0 })
    }

    /// Contenu copié depuis le dernier appel, s'il y en a. Interroge un simple compteur du système :
    /// peut être appelé souvent.
    pub fn poll(&mut self) -> Option<Item> {
        if self.watch.changed() {
            self.left = READS;
        }
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        match self.look() {
            Ok(item) => {
                self.left = 0;
                Some(item)
            }
            Err(_) if self.left > 0 => None,
            Err(e) => {
                log::info!("presse-papiers illisible : {e}");
                Some(Item::Other)
            }
        }
    }

    pub fn read(&mut self) -> Item {
        self.look().unwrap_or(Item::Other)
    }

    /// Échoue si le contenu n'a pas pu être lu pour l'instant.
    fn look(&mut self) -> Result<Item, Error> {
        let mut failed = None;
        // Le texte avant l'image : un tableur donne aussi une image des cellules copiées.
        for read in [Self::list, Self::text, Self::image] {
            match read(self) {
                Ok(Some(item)) => return Ok(item),
                Ok(None) | Err(Error::ContentNotAvailable | Error::ConversionFailure) => {}
                Err(Error::ClipboardOccupied) => return Err(Error::ClipboardOccupied),
                Err(e) => failed = Some(e),
            }
        }
        failed.map_or(Ok(Item::Other), Err)
    }

    fn list(&mut self) -> Result<Option<Item>, Error> {
        Ok(Some(self.inner.get().file_list()?).filter(|f| !f.is_empty()).map(Item::Files))
    }

    fn text(&mut self) -> Result<Option<Item>, Error> {
        Ok(Some(self.inner.get_text()?).filter(|t| !t.is_empty()).map(Item::Text))
    }

    fn image(&mut self) -> Result<Option<Item>, Error> {
        let i = self.inner.get_image()?;
        let (Ok(width), Ok(height)) = (i.width.try_into(), i.height.try_into()) else { return Ok(None) };
        Ok(Some(Item::Image(Arc::new(Picture { width, height, rgba: i.bytes.into_owned() }))))
    }

    /// Fichiers déjà copiés, même avant la création de cette valeur.
    pub fn files(&mut self) -> Option<Item> {
        self.list().ok().flatten()
    }

    /// Insiste un peu si un autre programme retient le presse-papiers.
    pub fn set(&mut self, item: &Item) -> Result<()> {
        for _ in 1..WRITES {
            match self.write(item) {
                Err(e) if matches!(e.downcast_ref(), Some(Error::ClipboardOccupied)) => std::thread::sleep(PAUSE),
                r => return r,
            }
        }
        self.write(item)
    }

    fn write(&mut self, item: &Item) -> Result<()> {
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
