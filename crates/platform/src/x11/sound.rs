//! Son par PulseAudio, ou PipeWire qui parle la même langue. La bibliothèque est cherchée au premier usage : un poste
//! qui ne l'a pas reste muet, sans empêcher le programme de démarrer.

use super::{silent, CHANNELS, RATE};
use anyhow::{bail, Context, Result};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::{null, NonNull};
use std::sync::OnceLock;
use std::time::Duration;

#[repr(C)]
struct Spec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct Buffers {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const FLOAT32: c_int = if cfg!(target_endian = "little") { 5 } else { 6 };
const PLAYBACK: c_int = 1;
const RECORD: c_int = 2;
const AUTO: u32 = u32::MAX;

/// Échantillons, toutes voies comprises, de `ms` millisecondes.
const fn samples(ms: usize) -> usize {
    RATE as usize * CHANNELS * ms / 1000
}

type New = unsafe extern "C" fn(
    *const c_char, *const c_char, c_int, *const c_char, *const c_char, *const Spec, *const c_void, *const Buffers, *mut c_int,
) -> *mut c_void;

struct Pulse {
    new: New,
    free: unsafe extern "C" fn(*mut c_void),
    read: unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int,
    write: unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int,
}

fn pulse() -> Result<&'static Pulse> {
    static LIB: OnceLock<Option<Pulse>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: bibliothèque publique, jamais déchargée, dont les fonctions ont ces signatures depuis toujours.
        unsafe {
            let lib = NonNull::new(libc::dlopen(c"libpulse-simple.so.0".as_ptr(), libc::RTLD_NOW))?;
            let find = |name: &CStr| NonNull::new(libc::dlsym(lib.as_ptr(), name.as_ptr())).map(|p| p.as_ptr());
            Some(Pulse {
                new: std::mem::transmute::<*mut c_void, New>(find(c"pa_simple_new")?),
                free: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void)>(find(c"pa_simple_free")?),
                read: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int>(
                    find(c"pa_simple_read")?,
                ),
                write: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int>(
                    find(c"pa_simple_write")?,
                ),
            })
        }
    })
    .as_ref()
    .context("PulseAudio absent de ce poste")
}

struct Stream {
    lib: &'static Pulse,
    raw: NonNull<c_void>,
}

impl Stream {
    fn open(direction: c_int, device: Option<&CStr>, buffers: Buffers) -> Result<Self> {
        let lib = pulse()?;
        let spec = Spec { format: FLOAT32, rate: RATE, channels: CHANNELS as u8 };
        let mut err = 0;
        // SAFETY: chaînes terminées par zéro et structures valides pendant l'appel ; un résultat nul est refusé.
        let raw = unsafe {
            (lib.new)(
                null(),
                c"Vifdesk".as_ptr(),
                direction,
                device.map_or(null(), CStr::as_ptr),
                c"Son du poste distant".as_ptr(),
                &spec,
                null(),
                &buffers,
                &mut err,
            )
        };
        let raw = NonNull::new(raw).with_context(|| format!("son indisponible (PulseAudio, erreur {err})"))?;
        Ok(Self { lib, raw })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: ouvert par `pa_simple_new` et fermé une seule fois.
        unsafe { (self.lib.free)(self.raw.as_ptr()) }
    }
}

/// Morceaux demandés à PulseAudio pendant qu'un programme joue, puis en silence. PulseAudio envoie sans cesse, même quand
/// rien ne joue : par petits morceaux, ce silence coûterait près de 3 % d'un coeur.
const FINE: usize = samples(20);
const COARSE: usize = samples(200);
/// Silence, en petits morceaux, avant de passer aux grands.
const CALM: u32 = 150;

/// Écoute ce que joue le poste.
pub struct Recorder {
    stream: Stream,
    buf: Vec<f32>,
    /// Morceaux muets de suite.
    quiet: u32,
}

impl Recorder {
    pub fn open() -> Result<Self> {
        Self::by(FINE)
    }

    fn by(piece: usize) -> Result<Self> {
        let buffers = Buffers { maxlength: AUTO, tlength: AUTO, prebuf: AUTO, minreq: AUTO, fragsize: (piece * 4) as u32 };
        Ok(Self { stream: Stream::open(RECORD, Some(c"@DEFAULT_MONITOR@"), buffers)?, buf: vec![0.0; piece], quiet: 0 })
    }

    /// Son joué depuis le dernier appel, muet ou non : `_wait` ne sert qu'à d'autres systèmes.
    pub fn read(&mut self, _wait: Duration) -> Result<&[f32]> {
        let coarse = self.buf.len() == COARSE;
        if coarse && self.quiet == 0 {
            log::debug!("son : un programme joue");
            *self = Self::by(FINE)?;
            log::debug!("son : petits morceaux");
        } else if !coarse && self.quiet >= CALM {
            *self = Self::by(COARSE)?;
            self.quiet = 1;
        }
        let mut err = 0;
        // SAFETY: `buf` a la taille annoncée, et toute suite d'octets est un f32 valide.
        let r = unsafe {
            (self.stream.lib.read)(self.stream.raw.as_ptr(), self.buf.as_mut_ptr().cast(), size_of_val(&self.buf[..]), &mut err)
        };
        if r < 0 {
            bail!("écoute du son interrompue (PulseAudio, erreur {err})");
        }
        self.quiet = if silent(&self.buf) { self.quiet.saturating_add(1) } else { 0 };
        Ok(&self.buf)
    }
}

/// Joue du son sur ce poste.
pub struct Speaker {
    stream: Stream,
    buf: Vec<f32>,
}

impl Speaker {
    pub fn open() -> Result<Self> {
        let ms = |ms| (samples(ms) * 4) as u32;
        let buffers = Buffers { maxlength: AUTO, tlength: ms(40), prebuf: ms(20), minreq: ms(10), fragsize: AUTO };
        Ok(Self { stream: Stream::open(PLAYBACK, None, buffers)?, buf: vec![0.0; samples(10)] })
    }

    /// Attend que l'appareil ait de la place, et la fait remplir par `fill`.
    pub fn play(&mut self, fill: impl FnOnce(&mut [f32])) -> Result<()> {
        fill(&mut self.buf);
        let mut err = 0;
        // SAFETY: `buf` a la taille annoncée.
        let r = unsafe {
            (self.stream.lib.write)(self.stream.raw.as_ptr(), self.buf.as_ptr().cast(), size_of_val(&self.buf[..]), &mut err)
        };
        if r < 0 {
            bail!("lecture du son interrompue (PulseAudio, erreur {err})");
        }
        Ok(())
    }
}
