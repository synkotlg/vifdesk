//! Messages échangés sur le réseau.
//!
//! Un message ajouté à la fin d'une énumération est ignoré par les versions qui ne le connaissent pas : il suffit d'augmenter
//! [`VERSION`]. Toute modification d'un message existant change aussi [`OLDEST`], et oblige à mettre à jour les deux postes.

use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{fmt, net::SocketAddr, str::FromStr};

pub const VERSION: u16 = 7;
/// Plus ancienne version avec laquelle celle-ci sait parler.
pub const OLDEST: u16 = 6;
/// Port UDP d'écoute par défaut d'un hôte.
pub const HOST_PORT: u16 = 47110;
/// Port UDP de découverte sur le réseau local.
pub const DISCOVERY_PORT: u16 = 47111;
/// Port UDP du serveur de mise en relation.
pub const RELAY_PORT: u16 = 47120;

pub const MAX_CONTROL_MSG: usize = 8 << 20;
pub const MAX_VIDEO_MSG: usize = 256 << 20;
pub const MAX_CLIPBOARD: usize = 4 << 20;

/// Identifiant public à 9 chiffres d'un poste.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeskId(u32);

impl DeskId {
    pub fn number(self) -> u32 {
        self.0
    }

    pub fn random() -> Self {
        Self(rand::random_range(100_000_000..1_000_000_000))
    }
    pub fn is_valid(self) -> bool {
        (100_000_000..1_000_000_000).contains(&self.0)
    }
}

impl fmt::Display for DeskId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} {:03} {:03}", self.0 / 1_000_000, self.0 / 1000 % 1000, self.0 % 1000)
    }
}

impl FromStr for DeskId {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let digits: String = s.chars().filter(|c| !matches!(c, ' ' | '-' | '\u{a0}' | '\u{202f}')).collect();
        ensure!(digits.len() == 9 && digits.bytes().all(|b| b.is_ascii_digit()), "un identifiant comporte 9 chiffres");
        let id = Self(digits.parse()?);
        ensure!(id.is_valid(), "un identifiant ne commence pas par 0");
        Ok(id)
    }
}

// ---------------------------------------------------------------------------------------------
// Authentification, sur le premier flux ouvert par le client.

#[derive(Serialize, Deserialize, Debug)]
pub struct Hello {
    pub version: u16,
    pub name: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Challenge {
    pub version: u16,
    pub name: String,
    /// Un élément par mot de passe accepté (temporaire, permanent).
    pub methods: Vec<PakeOffer>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct PakeOffer {
    pub salt: [u8; 16],
    pub msg: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Response {
    pub proofs: Vec<PakeProof>,
    pub purpose: Purpose,
}

/// Ce que vient faire le client. Rien d'autre ne démarre chez l'hôte.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Piloter le poste, en commençant par cet écran, comme [`ClientMsg::SelectDisplay`].
    Control { display: u8 },
    /// Échanger des fichiers, sans voir l'écran ni le piloter, jusqu'à un éventuel [`ClientMsg::Control`].
    Files,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct PakeProof {
    pub msg: Vec<u8>,
    pub confirm: [u8; 32],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Accepted { method: u8, confirm: [u8; 32] },
    BadPassword,
    /// Trop d'essais ; réessayer dans ce nombre de secondes.
    Locked { secs: u32 },
    Version { host: u16 },
    Busy,
}

/// Nom que se donne l'hôte, envoyé seulement après l'authentification : avant preuve du mot de passe, le `Challenge`
/// le laisse vide, pour ne pas révéler le nom du PC à qui connaît juste l'adresse ou l'identifiant.
#[derive(Serialize, Deserialize, Debug)]
pub struct Named {
    pub name: String,
}

// ---------------------------------------------------------------------------------------------
// Session.

/// Ce que l'hôte permet à un client. Appliqué par l'hôte ; le client ne fait que le montrer.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(default)]
pub struct Rights {
    pub screen: bool,
    pub mouse: bool,
    pub keyboard: bool,
    pub drawing: bool,
    pub clipboard: bool,
    pub files: bool,
    pub sound: bool,
}

impl Default for Rights {
    fn default() -> Self {
        Self { screen: true, mouse: true, keyboard: true, drawing: true, clipboard: true, files: true, sound: true }
    }
}

impl Rights {
    /// Ce qui s'applique vraiment. Sans l'écran, personne ne pilote à l'aveugle ; une session de fichiers ne permet
    /// rien d'autre.
    pub fn during(self, control: bool) -> Self {
        let seen = control && self.screen;
        Self {
            screen: seen,
            mouse: seen && self.mouse,
            keyboard: seen && self.keyboard,
            drawing: seen && self.drawing,
            clipboard: control && self.clipboard,
            files: self.files,
            sound: control && self.sound,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// S'adapte à la liaison ; net dès que l'image est calme.
    #[default]
    Auto,
    /// Fluidité d'abord : moins de données, affinage léger.
    Speed,
    /// Netteté d'abord : pour le réseau local.
    Sharp,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub quality: Quality,
    pub max_fps: u8,
    /// Le client veut entendre le poste.
    pub sound: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { quality: Quality::Auto, max_fps: 60, sound: true }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ClientMsg {
    /// Position absolue sur l'écran affiché, de 0 à 65535 sur chaque axe.
    MouseMove { x: u16, y: u16 },
    MouseButton { button: MouseButton, down: bool },
    /// En 120e de cran, comme `WHEEL_DELTA` sous Windows.
    Wheel { dx: i16, dy: i16 },
    /// Code matériel PC « set 1 » ; les touches étendues portent le préfixe 0xE000.
    Key { scancode: u16, down: bool },
    /// Relâche toutes les touches et tous les boutons : perte de focus, déconnexion.
    ReleaseAll,
    /// Accusé d'affichage d'une image, qui règle le débit de l'hôte.
    FrameAck { seq: u32 },
    SelectDisplay(u8),
    Settings(Settings),
    Clipboard(String),
    /// Points à relier au trait en cours, ou à un nouveau trait, dans le repère de `MouseMove`.
    Draw { tool: Tool, start: bool, points: Vec<(u16, u16)> },
    ClearDrawing,
    /// Une session de fichiers devient une session de contrôle.
    Control,
    /// Ctrl+Alt+Suppr, que Windows refuse aux touches simulées. Seulement après [`HostMsg::Secure`].
    SecureAttention,
}

/// Désigne tous les écrans à la fois.
pub const ALL_DISPLAYS: u8 = u8::MAX;
/// Adresse matérielle (MAC) d'une carte réseau.
pub type Card = [u8; 6];
/// Cartes annoncées et retenues.
pub const MAX_CARDS: usize = 4;
/// Points acceptés dans un message `Draw` ; le reste est ignoré.
pub const MAX_POINTS: usize = 512;
/// Couleur du crayon : rouge, vert, bleu.
pub const PEN_COLOR: [u8; 3] = [240, 50, 60];

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Pen,
    Eraser,
}

impl Tool {
    /// Épaisseur du trait en pixels, sur un écran de cette hauteur.
    pub fn width(self, screen_height: u32) -> u32 {
        match self {
            Tool::Pen => (screen_height / 270).max(3),
            Tool::Eraser => (screen_height / 27).max(24),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    /// RGBA non prémultiplié.
    pub rgba: Vec<u8>,
}

impl CursorShape {
    pub fn is_valid(&self) -> bool {
        (1..=256).contains(&self.width)
            && (1..=256).contains(&self.height)
            && self.rgba.len() == self.width as usize * self.height as usize * 4
            && self.hot_x < self.width
            && self.hot_y < self.height
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum HostMsg {
    /// `all` : taille de l'image de tous les écrans, si l'hôte peut les montrer ensemble.
    Displays { list: Vec<DisplayInfo>, current: u8, all: Option<(u32, u32)> },
    /// `None` : curseur masqué par l'application distante.
    Cursor(Option<CursorShape>),
    /// Le curseur distant a bougé sans que ce client en soit la cause.
    CursorPos { x: u16, y: u16 },
    Clipboard(String),
    /// Problème côté hôte à montrer à l'utilisateur (capture impossible, par exemple).
    Notice(String),
    /// La personne sur place se sert de sa souris ou de son clavier : le client n'a plus la main.
    LocalControl(bool),
    /// Fichiers qui viennent d'être copiés sur l'hôte, à récupérer si le client le veut. `None` : ils n'y sont plus.
    Files(Option<Offer>),
    /// Ce que l'hôte permet, au début puis à chaque changement.
    Rights(Rights),
    /// L'hôte sait aussi montrer l'écran de connexion et transmettre Ctrl+Alt+Suppr.
    Secure(bool),
    /// Une image vient d'être copiée sur l'hôte, à demander par [`FileAsk::PullImage`].
    Image(u32),
    /// Adresses des cartes réseau de l'hôte, qui permettent de le rallumer depuis le même réseau.
    Cards(Vec<Card>),
}

// ---------------------------------------------------------------------------------------------
// Fichiers. Chaque échange a son flux, ouvert par le client. Celui qui envoie donne la liste ; l'autre répond par la
// quantité qu'il a déjà, puis reçoit la suite par blocs et rend compte de ce qui est écrit.

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub id: u32,
    /// Premiers noms, pour l'affichage.
    pub names: Vec<String>,
    pub count: u32,
    /// Taille totale, si elle est connue sans parcourir de dossier.
    pub bytes: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum FileAsk {
    /// Le client envoie.
    Push,
    /// Le client demande les fichiers d'une [`Offer`].
    Pull { offer: u32 },
    /// Le client envoie l'image qu'il vient de copier : longueur sur 4 octets, puis [`crate::picture::Picture::pack`].
    PushImage,
    /// Le client demande l'image annoncée par [`HostMsg::Image`], qui arrive sous la même forme.
    PullImage(u32),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Chemin relatif, séparé par des `/`.
    pub path: String,
    /// `None` : un dossier.
    pub size: Option<u64>,
    /// Date de modification, en secondes depuis 1970.
    pub modified: Option<u64>,
}

/// Liste envoyée avant le contenu, ou la raison pour laquelle rien ne viendra.
pub type FileList = std::result::Result<Vec<FileEntry>, String>;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum FileAck {
    /// Octets déjà en place, restes d'un échange interrompu : l'envoi commence là.
    Start(u64),
    /// Octets écrits sur le disque depuis le début.
    Got(u64),
    Done,
    Failed(String),
}

// ---------------------------------------------------------------------------------------------
// Serveur de mise en relation.

#[derive(Serialize, Deserialize, Debug)]
pub enum ToRelay {
    /// Un hôte se déclare joignable. Son certificat TLS prouve qu'il est propriétaire de l'identifiant.
    Register { version: u16, key: String, id: DeskId, lan: Vec<SocketAddr> },
    Lookup { version: u16, key: String, id: DeskId },
}

pub type SessionToken = [u8; 16];

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum FromRelay {
    Registered,
    /// L'identifiant appartient déjà à un autre poste.
    IdTaken,
    /// À l'hôte : un client arrive, ouvrir le pare-feu vers ces adresses.
    Incoming { client: SocketAddr, relay_port: u16, token: SessionToken },
    /// Au client : adresses où tenter de joindre l'hôte.
    Found { host: SocketAddr, lan: Vec<SocketAddr>, relay_port: u16, token: SessionToken },
    Offline,
    BadKey,
    Version { relay: u16 },
    Overloaded,
}

/// Datagramme d'ouverture envoyé hors QUIC. Le premier octet nul le rend invalide en QUIC : il est
/// ignoré par le destinataire direct et reconnu par le relais.
pub const PUNCH_MAGIC: [u8; 4] = [0, b'V', b'F', b'P'];

pub fn punch(token: &SessionToken) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[..4].copy_from_slice(&PUNCH_MAGIC);
    b[4..].copy_from_slice(token);
    b
}

pub fn parse_punch(b: &[u8]) -> Option<SessionToken> {
    (b.len() == 20 && b[..4] == PUNCH_MAGIC).then(|| b[4..].try_into().unwrap())
}

// ---------------------------------------------------------------------------------------------
// Transport des messages : longueur sur 4 octets, puis postcard.

pub fn frame<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let mut buf = postcard::to_extend(msg, vec![0u8; 4])?;
    let n = (buf.len() - 4) as u32;
    buf[..4].copy_from_slice(&n.to_le_bytes());
    Ok(buf)
}

pub async fn send<T: Serialize>(s: &mut quinn::SendStream, msg: &T) -> Result<()> {
    s.write_all(&frame(msg)?).await?;
    Ok(())
}

pub async fn recv_bytes(s: &mut quinn::RecvStream, max: usize) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await.context("connexion fermée")?;
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        bail!("message de {len} octets refusé");
    }
    // Croissance au fil de l'arrivée : une longueur mensongère ne réserve pas la mémoire d'avance.
    let mut buf = Vec::with_capacity(len.min(1 << 20));
    while buf.len() < len {
        let chunk = s.read_chunk(len - buf.len(), true).await?.context("message interrompu")?;
        buf.extend_from_slice(&chunk.bytes);
    }
    Ok(buf)
}

pub async fn recv<T: DeserializeOwned>(s: &mut quinn::RecvStream, max: usize) -> Result<T> {
    parse(&recv_bytes(s, max).await?)
}

pub fn parse<T: DeserializeOwned>(msg: &[u8]) -> Result<T> {
    postcard::from_bytes(msg).context("message illisible")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiants() {
        let id: DeskId = "123 456 789".parse().unwrap();
        assert_eq!(id.to_string(), "123 456 789");
        assert_eq!("123-456-789".parse::<DeskId>().unwrap(), id);
        for bad in ["", "12345678", "012345678", "1234567890", "abc", "192.168.1.10", "12345678é"] {
            assert!(bad.parse::<DeskId>().is_err(), "{bad}");
        }
        assert!((0..1000).all(|_| DeskId::random().to_string().parse::<DeskId>().is_ok()));
    }

    #[test]
    fn paquet_douverture() {
        assert_eq!(parse_punch(&punch(&[7; 16])), Some([7; 16]));
        assert_eq!(parse_punch(&[0; 20]), None);
    }
}
