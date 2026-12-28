//! Son par WASAPI, en mode partagé. Windows fait lui-même la conversion vers le format de l'appareil.

use super::{CHANNELS, RATE};
use anyhow::{bail, Context, Result};
use std::time::{Duration, Instant};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetThreadPriority, WaitForSingleObject, THREAD_PRIORITY_HIGHEST,
};

/// Le son suit l'appareil choisi dans Windows : le choix est relu à ce rythme.
const CHECK: Duration = Duration::from_secs(2);

/// COM ouvert sur ce thread, refermé après tout ce qui en dépend.
struct Com;

impl Com {
    fn new() -> Result<Self> {
        // SAFETY: chaque ouverture réussie est suivie d'une fermeture, dans `drop`.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: voir `new`.
        unsafe { CoUninitialize() }
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: événement créé par `Device::open`, fermé une seule fois.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Appareil de sortie par défaut. L'ordre des champs est celui de leur fermeture.
struct Device {
    client: IAudioClient,
    list: IMMDeviceEnumerator,
    id: String,
    checked: Instant,
    event: Event,
    _com: Com,
}

impl Device {
    /// `loopback` : écouter ce que joue l'appareil, au lieu d'y jouer.
    fn open(loopback: bool, buffer: Duration) -> Result<Self> {
        let com = Com::new()?;
        let block = (CHANNELS * size_of::<f32>()) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * block as u32,
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let mut flags =
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        // SAFETY: COM est ouvert sur ce thread, `format` vit pendant l'appel et l'événement autant que le client.
        unsafe {
            let list: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = list.GetDefaultAudioEndpoint(eRender, eConsole).context("aucun appareil de sortie")?;
            let id = id(&device)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer.as_micros() as i64 * 10, 0, &format, None)?;
            let event = Event(CreateEventW(None, false, false, None)?);
            client.SetEventHandle(event.0)?;
            // Une tranche en retard s'entend, et ce travail dure quelques dizaines de microsecondes.
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            Ok(Self { client, list, id, checked: Instant::now(), event, _com: com })
        }
    }

    /// Erreur si un autre appareil a été choisi dans Windows.
    fn check(&mut self) -> Result<()> {
        if self.checked.elapsed() < CHECK {
            return Ok(());
        }
        self.checked = Instant::now();
        // SAFETY: COM est ouvert sur ce thread.
        let now = unsafe { id(&self.list.GetDefaultAudioEndpoint(eRender, eConsole)?)? };
        if now != self.id {
            bail!("autre appareil de sortie choisi");
        }
        Ok(())
    }

    fn wait(&self, max: Duration) {
        // SAFETY: événement valide tant que `self` existe.
        unsafe { WaitForSingleObject(self.event.0, max.as_millis() as u32) };
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: client valide, COM encore ouvert.
        let _ = unsafe { self.client.Stop() };
    }
}

/// # Safety
/// COM doit être ouvert sur ce thread.
unsafe fn id(device: &IMMDevice) -> Result<String> {
    let p: PWSTR = device.GetId()?;
    let s = p.to_string();
    CoTaskMemFree(Some(p.0.cast()));
    Ok(s?)
}

/// Écoute ce que joue le poste.
pub struct Recorder {
    capture: IAudioCaptureClient,
    buf: Vec<f32>,
    device: Device,
}

impl Recorder {
    pub fn open() -> Result<Self> {
        let device = Device::open(true, Duration::from_millis(200))?;
        // SAFETY: client initialisé ; COM est ouvert sur ce thread.
        let capture = unsafe {
            let c = device.client.GetService()?;
            device.client.Start()?;
            c
        };
        Ok(Self { capture, buf: Vec::new(), device })
    }

    /// Son joué depuis le dernier appel, ou rien après `wait` : Windows ne donne rien quand aucun programme ne joue.
    pub fn read(&mut self, wait: Duration) -> Result<&[f32]> {
        self.device.wait(wait);
        self.device.check()?;
        self.buf.clear();
        // SAFETY: `data` désigne `frames` échantillons de deux voies en f32 jusqu'à `ReleaseBuffer`.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize * CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.buf.resize(self.buf.len() + n, 0.0);
                } else {
                    self.buf.extend_from_slice(std::slice::from_raw_parts(data.cast(), n));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(&self.buf)
    }
}

/// Joue du son sur ce poste.
pub struct Speaker {
    render: IAudioRenderClient,
    /// Taille du tampon de l'appareil, en échantillons par voie.
    size: u32,
    device: Device,
}

impl Speaker {
    pub fn open() -> Result<Self> {
        let device = Device::open(false, Duration::from_millis(30))?;
        // SAFETY: client initialisé ; COM est ouvert sur ce thread.
        unsafe {
            let size = device.client.GetBufferSize()?;
            let render = device.client.GetService()?;
            device.client.Start()?;
            Ok(Self { render, size, device })
        }
    }

    /// Attend que l'appareil ait de la place, et la fait remplir par `fill`.
    pub fn play(&mut self, fill: impl FnOnce(&mut [f32])) -> Result<()> {
        self.device.wait(Duration::from_millis(100));
        self.device.check()?;
        // SAFETY: `GetBuffer` donne la place de `free` échantillons de deux voies en f32 jusqu'à `ReleaseBuffer`.
        unsafe {
            let free = self.size.saturating_sub(self.device.client.GetCurrentPadding()?);
            if free > 0 {
                let p = self.render.GetBuffer(free)?;
                let out = std::slice::from_raw_parts_mut(p.cast::<f32>(), free as usize * CHANNELS);
                out.fill(0.0);
                fill(out);
                self.render.ReleaseBuffer(free, 0)?;
            }
        }
        Ok(())
    }
}
