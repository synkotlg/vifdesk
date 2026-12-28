//! Encodeurs H.264 des cartes graphiques, par Media Foundation.
//!
//! Chaque encodeur vit sur son thread : un pilote figé ne doit pas figer l'écran partagé. `mfplat.dll` est chargée à la
//! demande, car Windows « N » ne l'a pas et refuserait sinon de lancer Vifdesk.

use anyhow::{anyhow, bail, ensure, Context, Result};
use std::mem::ManuallyDrop;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use vifdesk_core::codec::hardware::{stands_alone, Cards, Hardware};
use windows::core::{s, w, Interface, GUID, HRESULT, PWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Variant::VARIANT;

/// Ouverture d'un encodeur, pilote compris.
const OPENING: Duration = Duration::from_secs(5);
/// Attente d'un événement avant d'abandonner. La première image paie la mise en route.
const PATIENCE: Duration = Duration::from_secs(3);
/// Pas de l'attente : `GetEvent` sans délai resterait bloqué pour toujours sur un encodeur muet.
const STEP: Duration = Duration::from_micros(300);

type Enum = unsafe extern "system" fn(GUID, i32, *const MFT_REGISTER_TYPE_INFO, *const MFT_REGISTER_TYPE_INFO, *mut *mut Option<IMFActivate>, *mut u32) -> HRESULT;

type New<T> = unsafe extern "system" fn(*mut Option<T>) -> HRESULT;
type NewBuffer = unsafe extern "system" fn(u32, *mut Option<IMFMediaBuffer>) -> HRESULT;
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;

struct Api {
    enumerate: Enum,
    media_type: New<IMFMediaType>,
    sample: New<IMFSample>,
    buffer: NewBuffer,
}

impl Api {
    fn get() -> Result<&'static Self> {
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        API.get_or_init(|| Self::load().map_err(|e| format!("{e:#}"))).as_ref().map_err(|e| anyhow!("{e}"))
    }

    fn load() -> Result<Self> {
        // SAFETY: signatures de mfapi.h. La bibliothèque n'est jamais déchargée.
        unsafe {
            let lib = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).context("Media Foundation est absent de ce Windows")?;
            macro_rules! find {
                ($name:literal, $kind:ty) => {{
                    let f = GetProcAddress(lib, s!($name)).context(concat!($name, " introuvable"))?;
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $kind>(f)
                }};
            }
            find!("MFStartup", Startup)(MF_VERSION, MFSTARTUP_LITE).ok()?;
            Ok(Self {
                enumerate: find!("MFTEnumEx", Enum),
                media_type: find!("MFCreateMediaType", New<IMFMediaType>),
                sample: find!("MFCreateSample", New<IMFSample>),
                buffer: find!("MFCreateMemoryBuffer", NewBuffer),
            })
        }
    }

    /// Encodeurs H.264 présents.
    fn list(&self) -> Result<Vec<IMFActivate>> {
        let flags = if testing() { MFT_ENUM_FLAG_SYNCMFT.0 } else { MFT_ENUM_FLAG_HARDWARE.0 };
        let info = |sub| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub };
        let (input, output) = (info(MFVideoFormat_NV12), info(MFVideoFormat_H264));
        let (mut found, mut n) = (std::ptr::null_mut(), 0);
        // SAFETY: Windows alloue un tableau de `n` interfaces, dont nous devenons propriétaires.
        unsafe {
            (self.enumerate)(MFT_CATEGORY_VIDEO_ENCODER, flags | MFT_ENUM_FLAG_SORTANDFILTER.0, &input, &output, &mut found, &mut n).ok()?;
            if found.is_null() {
                return Ok(Vec::new());
            }
            let list = (0..n as usize).filter_map(|i| found.add(i).read()).collect();
            CoTaskMemFree(Some(found.cast()));
            Ok(list)
        }
    }

    fn new_type(&self, subtype: GUID, w: usize, h: usize) -> Result<IMFMediaType> {
        let pair = |a: u32, b: u32| (a as u64) << 32 | b as u64;
        let mut t = None;
        // SAFETY: `t` reçoit une interface neuve.
        unsafe {
            (self.media_type)(&mut t).ok()?;
            let t = t.context("type vide")?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w as u32, h as u32))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pair(60, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(t)
        }
    }

    fn new_sample(&self, room: usize) -> Result<(IMFSample, IMFMediaBuffer)> {
        let (mut s, mut b) = (None, None);
        // SAFETY: `s` et `b` reçoivent des interfaces neuves.
        unsafe {
            (self.sample)(&mut s).ok()?;
            (self.buffer)(room as u32, &mut b).ok()?;
            let (s, b) = (s.context("échantillon vide")?, b.context("tampon vide")?);
            s.AddBuffer(&b)?;
            Ok((s, b))
        }
    }
}

/// `VIFDESK_ENCODEUR=logiciel` prend l'encodeur logiciel de Windows, même lent, pour essayer sans carte graphique.
fn testing() -> bool {
    std::env::var("VIFDESK_ENCODEUR").is_ok_and(|v| v == "logiciel")
}

/// Media Foundation demande COM sur le thread qui l'emploie.
fn com() -> Result<()> {
    // SAFETY: jamais refermé, comme le thread qui l'ouvre finit aussitôt après son encodeur.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().context("COM") }
}

fn name(a: &IMFActivate) -> String {
    let (mut p, mut n) = (PWSTR::null(), 0);
    // SAFETY: chaîne allouée par Windows, rendue après copie.
    unsafe {
        if a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut n).is_err() {
            return "encodeur sans nom".into();
        }
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0.cast()));
        s
    }
}

pub struct Gpus;

impl Cards for Gpus {
    fn count(&self) -> usize {
        // Sur un thread à part : celui de l'appelant garde son réglage COM.
        let count = || com().and_then(|()| Api::get()?.list()).inspect_err(|e| log::info!("encodeurs vidéo : {e:#}")).map_or(0, |l| l.len());
        std::thread::spawn(count).join().unwrap_or(0)
    }

    fn slack(&self) -> f32 {
        if testing() { 1000.0 } else { 3.0 }
    }

    fn open(&self, n: usize, w: usize, h: usize, bps: u32) -> Result<Box<dyn Hardware>> {
        let (jobs, inbox) = channel();
        let (outbox, done) = channel();
        let (tell, told) = channel();
        std::thread::Builder::new().name("carte".into()).spawn(move || {
            let mut s = match com().and_then(|()| Session::open(n, w, h, bps)) {
                Ok(s) => s,
                Err(e) => return drop(tell.send(Err(e))),
            };
            let _ = tell.send(Ok(s.name.clone()));
            while let Ok(job) = inbox.recv() {
                match job {
                    Job::Bps(bps) => s.set(&CODECAPI_AVEncCommonMeanBitRate, bps.into(), "débit"),
                    Job::Image(img, key) => {
                        let r = s.encode(&img, key);
                        if outbox.send((r, img)).is_err() {
                            return;
                        }
                    }
                }
            }
        })?;
        let name = told.recv_timeout(OPENING).map_err(|_| anyhow!("ouverture sans réponse"))??;
        Ok(Box::new(Remote { name, jobs, done: Mutex::new(done), spare: Vec::new() }))
    }
}

enum Job {
    Image(Vec<u8>, bool),
    Bps(u32),
}

/// Flux obtenu, et la place de l'image, à resservir.
type Done = (Result<Vec<u8>>, Vec<u8>);

/// L'encodeur, vu de l'extérieur de son thread.
struct Remote {
    name: String,
    jobs: Sender<Job>,
    done: Mutex<Receiver<Done>>,
    spare: Vec<u8>,
}

impl Hardware for Remote {
    fn submit(&mut self, nv12: &[u8], key: bool) -> Result<()> {
        let mut img = std::mem::take(&mut self.spare);
        img.clear();
        img.extend_from_slice(nv12);
        self.jobs.send(Job::Image(img, key)).map_err(|_| anyhow!("{} : arrêté", self.name))
    }

    fn collect(&mut self, wait: Duration) -> Result<Vec<u8>> {
        let got = self.done.get_mut().unwrap().recv_timeout(wait);
        let (r, img) = got.map_err(|e| match e {
            RecvTimeoutError::Timeout => anyhow!("{} : pas de réponse en {} ms", self.name, wait.as_millis()),
            RecvTimeoutError::Disconnected => anyhow!("{} : arrêté", self.name),
        })?;
        self.spare = img;
        r.with_context(|| self.name.clone())
    }

    fn set_bps(&mut self, bps: u32) {
        let _ = self.jobs.send(Job::Bps(bps));
    }

    fn name(&self) -> &str {
        &self.name
    }
}

struct Session {
    name: String,
    api: &'static Api,
    activate: IMFActivate,
    mft: IMFTransform,
    codec: Option<ICodecAPI>,
    /// Présent si l'encodeur est asynchrone, comme tous ceux des cartes.
    events: Option<IMFMediaEventGenerator>,
    /// Images que l'encodeur demande, et flux qu'il a prêts.
    wanted: u32,
    ready: u32,
    input: u32,
    output: u32,
    /// L'encodeur fournit la place du flux ; sinon, taille à prévoir.
    room: Option<usize>,
    start: Instant,
    last: i64,
}

enum Output {
    Data(Vec<u8>),
    /// L'encodeur a changé son format de sortie : redemander.
    Again,
    /// Il veut d'autres images avant de rendre celle-ci.
    More,
}

impl Session {
    fn open(n: usize, w: usize, h: usize, bps: u32) -> Result<Self> {
        let api = Api::get()?;
        let activate = api.list()?.into_iter().nth(n).context("encodeur disparu")?;
        let name = name(&activate);
        Self::start(api, activate, name.clone(), w, h, bps).with_context(|| name)
    }

    fn start(api: &'static Api, activate: IMFActivate, name: String, w: usize, h: usize, bps: u32) -> Result<Self> {
        // SAFETY: appels de Media Foundation dans l'ordre de sa documentation ; chaque pointeur vise une variable vivante.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject()?;
            let attributes = mft.GetAttributes().ok();
            let asynchronous = attributes.as_ref().is_some_and(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).is_ok_and(|v| v != 0));
            if let Some(a) = attributes.filter(|_| asynchronous) {
                a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let events = if asynchronous { Some(mft.cast()?) } else { None };
            let (mut input, mut output) = ([0], [0]);
            if mft.GetStreamIDs(&mut input, &mut output).is_err() {
                // Numérotation par défaut.
                (input, output) = ([0], [0]);
            }
            let codec = mft.cast().ok();
            let mut s = Self {
                name,
                api,
                activate,
                mft,
                codec,
                events,
                wanted: 0,
                ready: 0,
                input: input[0],
                output: output[0],
                room: None,
                start: Instant::now(),
                last: -1,
            };
            s.set(&CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_CBR.0 as u32).into(), "débit constant");
            s.set(&CODECAPI_AVEncCommonMeanBitRate, bps.into(), "débit");
            s.set(&CODECAPI_AVLowLatencyMode, true.into(), "faible latence");
            s.set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into(), "images B");
            // Une image complète coûte cher à la liaison : la plus longue suite que l'encodeur accepte.
            let gop = |n: &u32| s.codec.as_ref().is_some_and(|c| c.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(*n)).is_ok());
            if ![36_000, 3600, 1000, 600, 300].iter().any(gop) {
                log::debug!("{} : longueur des suites non réglable", s.name);
            }
            let t = api.new_type(MFVideoFormat_H264, w, h)?;
            t.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
            // Notre décodeur rend ces images sans attendre la suivante, ce qu'il ne garantit pas pour les autres profils.
            t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            s.mft.SetOutputType(s.output, &t, 0).context("format de sortie refusé")?;
            let t = api.new_type(MFVideoFormat_NV12, w, h)?;
            t.SetUINT32(&MF_MT_DEFAULT_STRIDE, w as u32)?;
            s.mft.SetInputType(s.input, &t, 0).context("format d'entrée refusé")?;
            s.learn(w * h)?;
            s.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            s.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(s)
        }
    }

    /// Demande qui fournit la place du flux.
    fn learn(&mut self, pixels: usize) -> Result<()> {
        // SAFETY: simple lecture.
        let info = unsafe { self.mft.GetOutputStreamInfo(self.output)? };
        let provided = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        self.room = (info.dwFlags & provided == 0).then_some((info.cbSize as usize).max(pixels * 3 / 2));
        Ok(())
    }

    fn set(&self, what: &GUID, value: VARIANT, label: &str) {
        let Some(c) = &self.codec else { return };
        // SAFETY: `value` est vivant pendant l'appel.
        if let Err(e) = unsafe { c.SetValue(what, &value) } {
            log::debug!("{} : réglage « {label} » refusé : {e}", self.name);
        }
    }

    /// Attend que `count` ne soit plus nul, puis en retire un.
    fn take(&mut self, count: fn(&mut Self) -> &mut u32) -> Result<()> {
        let Some(events) = self.events.clone() else { return Ok(()) };
        let since = Instant::now();
        while *count(self) == 0 {
            // SAFETY: appel sans pointeur.
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => {
                    // SAFETY: lectures sur un événement vivant.
                    let (kind, status) = unsafe { (e.GetType()?, e.GetStatus()?) };
                    status.ok()?;
                    self.wanted += (kind == METransformNeedInput.0 as u32) as u32;
                    self.ready += (kind == METransformHaveOutput.0 as u32) as u32;
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    ensure!(since.elapsed() < PATIENCE, "ne rend pas l'image confiée");
                    std::thread::sleep(STEP);
                }
                Err(e) => return Err(e.into()),
            }
        }
        *count(self) -= 1;
        Ok(())
    }

    fn encode(&mut self, nv12: &[u8], key: bool) -> Result<Vec<u8>> {
        self.take(|s| &mut s.wanted)?;
        if key {
            self.set(&CODECAPI_AVEncVideoForceKeyFrame, 1u32.into(), "image complète");
        }
        let (sample, buffer) = self.api.new_sample(nv12.len())?;
        // L'heure réelle, en centaines de nanosecondes, toujours croissante.
        self.last = (self.start.elapsed().as_nanos() as i64 / 100).max(self.last + 1);
        // SAFETY: `Lock` donne au moins la place demandée à la création.
        unsafe {
            let mut p = std::ptr::null_mut();
            buffer.Lock(&mut p, None, None)?;
            p.copy_from_nonoverlapping(nv12.as_ptr(), nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(nv12.len() as u32)?;
            sample.SetSampleTime(self.last)?;
            sample.SetSampleDuration(10_000_000 / 60)?;
            self.mft.ProcessInput(self.input, &sample, 0).context("image refusée")?;
        }
        let data = loop {
            self.take(|s| &mut s.ready)?;
            match self.pull()? {
                Output::Data(d) => break d,
                Output::Again => {}
                Output::More => bail!("garde des images d'avance"),
            }
        };
        if key && !stands_alone(&data) {
            // Certains encodeurs donnent les réglages du flux à part.
            return Ok([self.header().unwrap_or_default(), data].concat());
        }
        Ok(data)
    }

    fn header(&self) -> Option<Vec<u8>> {
        // SAFETY: `out` a la taille annoncée.
        unsafe {
            let t = self.mft.GetOutputCurrentType(self.output).ok()?;
            let mut out = vec![0; t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? as usize];
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut out, None).ok()?;
            Some(out)
        }
    }

    fn pull(&mut self) -> Result<Output> {
        let sample = self.room.map(|n| self.api.new_sample(n)).transpose()?.map(|(s, _)| s);
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        // SAFETY: `out` et `status` sont vivants ; les deux interfaces rendues sont reprises une seule fois.
        let (r, sample) = unsafe {
            let r = self.mft.ProcessOutput(0, &mut out, &mut status);
            ManuallyDrop::drop(&mut out[0].pEvents);
            (r, ManuallyDrop::take(&mut out[0].pSample))
        };
        match r {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Output::More),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // SAFETY: le format proposé est aussitôt accepté.
                unsafe {
                    let t = self.mft.GetOutputAvailableType(self.output, 0)?;
                    self.mft.SetOutputType(self.output, &t, 0)?;
                }
                let known = self.room.unwrap_or(0) * 2 / 3;
                self.learn(known)?;
                return Ok(Output::Again);
            }
            Err(e) => return Err(e).context("lecture du flux"),
        }
        let sample = sample.context("flux absent")?;
        // SAFETY: `Lock` donne `n` octets lisibles jusqu'à `Unlock`.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut n) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut p, None, Some(&mut n))?;
            let data = if n > 0 { std::slice::from_raw_parts(p, n as usize).to_vec() } else { Vec::new() };
            buffer.Unlock()?;
            Ok(Output::Data(data))
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: dernier usage de l'encodeur ; `ShutdownObject` libère la place qu'il tient sur la carte.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}
