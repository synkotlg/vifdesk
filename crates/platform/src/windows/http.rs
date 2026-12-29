//! Téléchargement par WinHTTP : Windows fournit les certificats, leur vérification et le proxy.

use super::agent::zero;
use anyhow::{ensure, Context, Result};
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::core::{w, Error, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

/// Une réponse au compte-gouttes ne doit pas durer sans fin.
const LIMIT: Duration = Duration::from_secs(20 * 60);

struct Handle(*mut c_void);

impl Handle {
    fn new(h: *mut c_void, what: &'static str) -> Result<Self> {
        ensure!(!h.is_null(), "{what} : {}", reason(&Error::from_thread()));
        Ok(Self(h))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: ouvert par WinHTTP, fermé une seule fois.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Les textes de WinHTTP ne sont pas dans la table des messages du système : seul le code en reste.
fn reason(e: &Error) -> String {
    match e.code().0 as u32 & 0xffff {
        ERROR_WINHTTP_NAME_NOT_RESOLVED | ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_TIMEOUT => "pas de réponse, vérifier la connexion à Internet".into(),
        ERROR_WINHTTP_SECURE_FAILURE => "certificat refusé par Windows".into(),
        n if (12000..12200).contains(&n) => format!("erreur {n} de WinHTTP"),
        _ => e.message(),
    }
}

pub fn fetch(url: &str, max: u64, sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let (scheme, rest) = url.split_once("://").context("adresse invalide")?;
    let (host, path) = rest.split_once('/').context("adresse invalide")?;
    let secure = scheme == "https";
    let (host, port) = match host.split_once(':') {
        Some((h, p)) => (h, p.parse()?),
        None => (host, if secure { 443 } else { 80 }),
    };
    let (wide_host, wide_path) = (zero(host), zero(&format!("/{path}")));
    let flags = if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
    let end = Instant::now() + LIMIT;
    let said = |what: &'static str| move |e: Error| anyhow::anyhow!("{what} : {}", reason(&e));
    // SAFETY: les chaînes et les tampons vivent pendant les appels ; chaque objet est fermé par `Handle`, dans l'ordre inverse.
    unsafe {
        let session = WinHttpOpen(w!("Vifdesk"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        let session = Handle::new(session, "accès au Web")?;
        WinHttpSetTimeouts(session.0, 15_000, 15_000, 15_000, 30_000)?;
        let link = Handle::new(WinHttpConnect(session.0, PCWSTR(wide_host.as_ptr()), port, 0), "accès au Web")?;
        let ask = WinHttpOpenRequest(link.0, w!("GET"), PCWSTR(wide_path.as_ptr()), None, None, std::ptr::null(), flags);
        let ask = Handle::new(ask, "accès au Web")?;
        // Une redirection de https vers http est refusée d'elle-même.
        WinHttpSendRequest(ask.0, None, None, 0, 0, 0).map_err(said("accès au Web"))?;
        WinHttpReceiveResponse(ask.0, std::ptr::null_mut()).map_err(said("accès au Web"))?;
        let (mut status, mut size) = (0u32, 4u32);
        let level = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
        WinHttpQueryHeaders(ask.0, level, None, Some((&raw mut status).cast()), &mut size, std::ptr::null_mut()).map_err(said("accès au Web"))?;
        ensure!(status == 200, "{host} a répondu {status}");
        let mut buf = vec![0u8; 64 << 10];
        let mut total = 0;
        loop {
            let mut n = 0;
            WinHttpReadData(ask.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n).map_err(said("téléchargement"))?;
            if n == 0 {
                return Ok(());
            }
            total += n as u64;
            ensure!(total <= max, "réponse plus longue que prévu");
            ensure!(Instant::now() < end, "téléchargement trop lent");
            sink(&buf[..n as usize])?;
        }
    }
}
