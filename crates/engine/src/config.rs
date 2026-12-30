//! Réglages persistants du poste.

use crate::directory::{Listing, Way};
use crate::door::{self, looks_like_code, Invite};
use crate::host::HostOptions;
use crate::platform;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use vifdesk_core::auth::Secret;
use vifdesk_core::proto::{Card, DeskId, Rights, HOST_PORT};
use vifdesk_core::quic::Identity;

/// Où en est l'accès par Internet.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Access {
    /// L'identifiant suffit pour entrer, ou non.
    pub listing: Option<Listing>,
    pub invite: Option<Invite>,
}

impl Access {
    pub const LISTED: &str = "Prêt pour Internet : l'identifiant et le mot de passe suffisent.";

    /// Prêt à laisser entrer par l'identifiant : inscrit, et la porte est ouverte.
    pub fn ready(&self) -> bool {
        self.listing == Some(Listing::Listed) && self.code().is_some()
    }

    pub fn code(&self) -> Option<&str> {
        match &self.invite {
            Some(Invite::Code(c)) => Some(c),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    pub id: DeskId,
    #[serde(with = "hex")]
    cert: Vec<u8>,
    #[serde(with = "hex")]
    key: Vec<u8>,
    /// Mot de passe permanent, pour l'accès sans personne devant le poste.
    password: Option<StoredSecret>,
    pub port: u16,
    /// Serveur de mise en relation, `hôte` ou `hôte:port`. Vide : réseau local et adresses directes.
    #[serde(default)]
    pub relay: String,
    #[serde(default)]
    pub relay_key: String,
    /// On peut entrer sur ce poste par Internet, avec son identifiant.
    #[serde(default)]
    pub internet: bool,
    /// Adresses des postes déjà entrés par invitation.
    #[serde(default)]
    pub guests: Vec<SocketAddrV4>,
    #[serde(default)]
    pub recent: Vec<Recent>,
    /// Ce que peut faire un poste qui se connecte à celui-ci, au début de chaque session.
    #[serde(default)]
    pub rights: Rights,
    /// Le son des postes contrôlés est coupé ici.
    #[serde(default)]
    pub muted: bool,
    /// Encoder la vidéo par le processeur seulement, sans la carte graphique.
    #[serde(default)]
    pub no_card: bool,
    /// Ne pas chercher ni installer les nouvelles versions de soi-même.
    #[serde(default)]
    pub no_update: bool,
    /// Sert sans être installé : ne plus le proposer à l'ouverture.
    #[serde(default)]
    pub portable: bool,
    #[serde(skip)]
    path: PathBuf,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct StoredSecret {
    #[serde(with = "hex")]
    salt: [u8; 16],
    #[serde(with = "hex")]
    key: [u8; 32],
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Recent {
    pub target: String,
    /// Nom que se donne le poste.
    pub name: String,
    /// Nom choisi ici, s'il y en a un.
    #[serde(default)]
    pub label: String,
    /// De quoi le rallumer depuis le même réseau.
    #[serde(default)]
    pub cards: Vec<Card>,
    /// Port par lequel on y est entré par Internet la dernière fois. Avant la version 0.20 ; depuis, voir `way`.
    #[serde(default, skip_serializing)]
    door: u16,
    #[serde(default)]
    way: Way,
    #[serde(default)]
    secret: Option<StoredSecret>,
}

impl Recent {
    fn way(&self) -> Way {
        if self.way.port == 0 { Way { port: self.door, ..self.way } } else { self.way }
    }

    /// Nom à montrer.
    pub fn shown(&self) -> &str {
        if self.label.is_empty() { &self.name } else { &self.label }
    }

    /// Accès mémorisé à la demande de l'utilisateur.
    pub fn secret(&self) -> Option<Secret> {
        self.secret.as_ref().map(|s| Secret { salt: s.salt, key: s.key })
    }
}

pub fn default_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("VIFDESK_DIR") {
        return Ok(d.into());
    }
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from).map(|p| p.join("Vifdesk"));
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|p| p.join("vifdesk"));
    base.context("dossier de configuration introuvable")
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_from(&default_dir()?)
    }

    pub fn load_from(dir: &Path) -> Result<Self> {
        let path = dir.join("config.json");
        match std::fs::read(&path) {
            Ok(b) => {
                // Un fichier illisible n'est jamais écrasé : il contient l'identité du poste.
                let mut c: Self = serde_json::from_slice(&b).with_context(|| format!("{} illisible", path.display()))?;
                c.path = path;
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let id = Identity::generate()?;
                let c = Self {
                    id: DeskId::random(),
                    cert: id.cert,
                    key: id.key,
                    password: None,
                    port: HOST_PORT,
                    relay: String::new(),
                    relay_key: String::new(),
                    internet: true,
                    guests: Vec::new(),
                    recent: Vec::new(),
                    rights: Rights::default(),
                    muted: false,
                    no_card: false,
                    no_update: false,
                    portable: false,
                    path,
                };
                c.save()?;
                Ok(c)
            }
            Err(e) => Err(e).with_context(|| format!("lecture de {}", path.display())),
        }
    }

    /// Relit le fichier, applique `f` et enregistre : l'accueil et les visionneuses sont des
    /// processus distincts qui partagent ce fichier.
    pub fn update(f: impl FnOnce(&mut Self)) -> Result<Self> {
        let mut c = Self::load()?;
        f(&mut c);
        c.save()?;
        Ok(c)
    }

    /// Efface les réglages de ce poste : son identité, ses accès et ses choix. Seulement ce que Vifdesk a écrit, car
    /// `VIFDESK_DIR` peut désigner n'importe quel dossier.
    pub fn erase() -> Result<()> {
        let dir = default_dir()?;
        for name in ["config.json", "config.tmp", "internet.json", "annuaire.txt", "box.txt", "host.lock"] {
            match std::fs::remove_file(dir.join(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("suppression de {name}")),
                _ => {}
            }
        }
        // Reste d'un téléchargement. Le dossier lui-même ne part que s'il est vide.
        let _ = std::fs::remove_dir_all(dir.join("maj"));
        let _ = std::fs::remove_dir(&dir);
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        let dir = self.path.parent().context("chemin de configuration invalide")?;
        std::fs::create_dir_all(dir).with_context(|| format!("création de {}", dir.display()))?;
        // Écriture à côté puis renommage : une coupure de courant ne laisse pas un fichier à moitié écrit.
        let tmp = self.path.with_extension("tmp");
        write_private(&tmp, &serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("écriture de {}", self.path.display()))
    }

    /// Ce que l'agent de l'accès complet doit savoir pour partager ce poste à son tour. Les accès aux autres postes n'en font
    /// pas partie.
    pub fn settings(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Self { recent: Vec::new(), ..self.clone() })?)
    }

    /// Enregistre dans `dir` des réglages donnés par [`Self::settings`].
    pub fn adopt(dir: &Path, settings: &[u8]) -> Result<()> {
        let mut c: Self = serde_json::from_slice(settings).context("réglages illisibles")?;
        c.recent.clear();
        c.path = dir.join("config.json");
        c.save()
    }

    /// De quoi partager ce poste.
    pub fn host_options(&self, secrets: Vec<Secret>) -> HostOptions {
        crate::card::CARD.allow(!self.no_card);
        // Laissé par les versions qui passaient par la box. Contient l'adresse Internet du poste.
        let _ = std::fs::remove_file(self.path.with_file_name("box.txt"));
        HostOptions {
            name: platform::hostname(),
            id: self.id,
            identity: self.identity(),
            port: self.port,
            secrets,
            relay: self.relay.clone(),
            relay_key: self.relay_key.clone(),
            internet: self.internet,
            peers: Some(self.peers()),
            guests: self.guests.clone(),
            rights: self.rights,
        }
    }

    pub fn identity(&self) -> Identity {
        Identity { cert: self.cert.clone(), key: self.key.clone() }
    }

    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }

    pub fn password(&self) -> Option<Secret> {
        self.password.as_ref().map(|s| Secret { salt: s.salt, key: s.key })
    }

    /// `None` supprime l'accès permanent.
    pub fn set_password(&mut self, password: Option<&str>) {
        self.password = password.map(|p| {
            let s = Secret::new(p);
            StoredSecret { salt: s.salt, key: s.key }
        });
    }

    pub fn recent(&self, target: &str) -> Option<&Recent> {
        self.recent.iter().find(|r| r.target == target)
    }

    /// Place le poste en tête des récents. `secret` remplace l'accès mémorisé ; `None` l'oublie.
    pub fn remember(&mut self, target: &str, name: &str, secret: Option<&Secret>) {
        let secret = secret.map(|s| StoredSecret { salt: s.salt, key: s.key });
        // Une nouvelle invitation du même poste remplace l'ancienne, qui ne mène plus nulle part.
        let again = |r: &Recent| r.target == target || looks_like_code(target) && looks_like_code(&r.target) && r.name == name;
        let old = self.recent.iter().find(|r| again(r));
        let (label, cards, way) = old.map(|r| (r.label.clone(), r.cards.clone(), r.way())).unwrap_or_default();
        self.recent.retain(|r| !again(r));
        self.recent.insert(0, Recent { target: target.into(), name: name.into(), label, cards, door: 0, way, secret });
        self.recent.truncate(12);
    }

    /// Un poste est entré par invitation : il n'aura plus de code à donner.
    pub fn remember_guest(&mut self, at: SocketAddrV4) {
        door::remember(&mut self.guests, at);
    }

    /// Par où ce poste est déjà entré par Internet chez un autre. Port 0 s'il n'y est jamais entré.
    pub fn way_to(&self, target: &str) -> Way {
        let way = |r: &Recent| Way { port: if r.way().port == 0 { door::first_port(self.id) } else { r.way().port }, ..r.way() };
        self.recent(target).map(way).unwrap_or_default()
    }

    pub fn remember_way(&mut self, target: &str, way: Way) {
        self.recent.iter_mut().filter(|r| r.target == target).for_each(|r| r.way = way);
    }

    /// Donne un nom à un poste récent. Vide, ou identique au sien : il reprend le sien.
    pub fn rename(&mut self, target: &str, label: &str) {
        for r in self.recent.iter_mut().filter(|r| r.target == target) {
            let label: String = label.trim().chars().filter(|c| !c.is_control()).take(64).collect();
            r.label = if label == r.name { String::new() } else { label };
        }
    }

    pub fn remember_cards(&mut self, target: &str, cards: &[Card]) {
        self.recent.iter_mut().filter(|r| r.target == target).for_each(|r| r.cards = cards.to_vec());
    }

    /// Nom donné ici à un poste, ou à défaut ce qui sert à le joindre.
    pub fn title(&self, target: &str) -> String {
        self.recent(target).map(|r| &r.label).filter(|l| !l.is_empty()).map_or(target, |l| l).to_owned()
    }

    pub fn forget(&mut self, target: &str) {
        self.recent.retain(|r| r.target != target);
    }

    /// Où retenir des machines de l'annuaire public.
    pub fn peers(&self) -> PathBuf {
        self.path.with_file_name("annuaire.txt")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Note l'état de l'accès par Internet pour les autres processus : quand le partage tourne sans fenêtre, l'accueil et
    /// la ligne de commande doivent pouvoir le montrer.
    pub fn note_access(&self, a: &Access) {
        let r = serde_json::to_vec(a).map_err(Into::into).and_then(|b| write_private(&self.path.with_file_name("internet.json"), &b));
        if let Err(e) = r {
            log::warn!("état de l'accès par Internet non enregistré : {e:#}");
        }
    }

    /// État noté par le processus qui partage ce poste.
    pub fn noted_access(&self) -> Access {
        let read = || serde_json::from_slice(&std::fs::read(self.path.with_file_name("internet.json")).ok()?).ok();
        read().unwrap_or_default()
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path).with_context(|| format!("écriture de {}", path.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aller_retour() {
        let dir = std::env::temp_dir().join(format!("vifdesk-test-{}", std::process::id()));
        let mut c = Config::load_from(&dir).unwrap();
        c.set_password(Some("un mot de passe"));
        c.remember("123 456 789", "salon", c.password().as_ref());
        c.remember("10.0.0.2", "bureau", None);
        // Un nom choisi survit aux connexions suivantes.
        c.rename("10.0.0.2", " PC de Léa\n ");
        c.remember_cards("10.0.0.2", &[[1, 2, 3, 4, 5, 6]]);
        c.remember("10.0.0.2", "bureau", None);
        // Le port par lequel on est entré aussi. Sans lui, c'est celui des versions d'avant.
        assert_eq!((c.way_to("10.0.0.2").port, c.way_to("inconnu").port), (door::first_port(c.id), 0));
        c.recent[0].door = 36122;
        assert_eq!(c.way_to("10.0.0.2").port, 36122);
        let way = Way { port: 36123, ..Way::default() };
        c.remember_way("10.0.0.2", way);
        c.remember("10.0.0.2", "bureau", None);
        assert_eq!(c.way_to("10.0.0.2"), way);
        assert_eq!((c.title("10.0.0.2"), c.title("123 456 789")), ("PC de Léa".into(), "123 456 789".into()));
        c.save().unwrap();
        let d = Config::load_from(&dir).unwrap();
        assert_eq!((d.recent[0].shown(), d.recent[0].cards.len()), ("PC de Léa", 1));
        c.rename("10.0.0.2", "bureau");
        assert_eq!((c.recent[0].shown(), c.recent[0].label.as_str()), ("bureau", ""));
        assert_eq!((c.id, &c.cert, &c.key), (d.id, &d.cert, &d.key));
        assert_eq!(d.recent[0].name, "bureau");
        assert_eq!(d.recent("123 456 789").unwrap().secret().unwrap().key, d.password().unwrap().key);
        // Le mot de passe en clair n'est écrit nulle part.
        assert!(!std::fs::read_to_string(c.path()).unwrap().contains("un mot de passe"));
        // Un fichier abîmé est signalé, pas remplacé.
        std::fs::write(d.path(), "{").unwrap();
        assert!(Config::load_from(&dir).is_err());
        assert_eq!(std::fs::read_to_string(d.path()).unwrap(), "{");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
