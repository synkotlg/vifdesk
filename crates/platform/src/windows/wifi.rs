//! Wi-Fi pendant une session : demande au pilote de rester sur la liaison au lieu de partir chercher d'autres réseaux, ce qui
//! suspend tout échange pendant quelques dizaines de millisecondes.
//!
//! Le réglage tient au descripteur : le fermer, ou quitter le programme, rend au pilote son comportement habituel.

use anyhow::{ensure, Context, Result};
use std::ffi::c_void;
use std::sync::Mutex;
use windows::core::{s, w, GUID};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_media_streaming_mode, WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST, WLAN_INTF_OPCODE,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

type Reserved = *const c_void;

struct Steady {
    handle: isize,
    close: unsafe extern "system" fn(HANDLE, Reserved) -> u32,
}

/// Ce qui est demandé, et ce qui est en place.
static STATE: Mutex<(bool, Option<Steady>)> = Mutex::new((false, None));

/// Sur un thread à part : le service du Wi-Fi peut mettre du temps à répondre, et une session ne doit pas l'attendre.
pub fn steady(on: bool) {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).0 = on;
    std::thread::spawn(|| {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        match &*state {
            (true, None) => match open() {
                Ok((s, cards)) => {
                    log::info!("Wi-Fi maintenu sur sa liaison : {cards} carte(s)");
                    state.1 = Some(s);
                }
                Err(e) => log::debug!("Wi-Fi inchangé : {e:#}"),
            },
            (false, Some(_)) => state.1 = None,
            _ => {}
        }
    });
}

impl Drop for Steady {
    fn drop(&mut self) {
        // SAFETY: descripteur ouvert par `open`, fermé une seule fois.
        unsafe { (self.close)(HANDLE(self.handle as _), std::ptr::null()) };
    }
}

/// `wlanapi.dll` se charge à la demande : elle manque sur certains Windows.
fn open() -> Result<(Steady, usize)> {
    // SAFETY: signatures de `wlanapi.h` ; la bibliothèque reste chargée ; la liste est lue dans les bornes qu'elle annonce, puis
    // rendue au service.
    unsafe {
        let lib = LoadLibraryExW(w!("wlanapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).context("pas de Wi-Fi sur ce Windows")?;
        macro_rules! find {
            ($name:literal, $sig:ty) => {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, $sig>(GetProcAddress(lib, s!($name)).context($name)?)
            };
        }
        let open = find!("WlanOpenHandle", unsafe extern "system" fn(u32, Reserved, *mut u32, *mut HANDLE) -> u32);
        let list = find!("WlanEnumInterfaces", unsafe extern "system" fn(HANDLE, Reserved, *mut *mut WLAN_INTERFACE_INFO_LIST) -> u32);
        let set = find!("WlanSetInterface", unsafe extern "system" fn(HANDLE, *const GUID, WLAN_INTF_OPCODE, u32, *const c_void, Reserved) -> u32);
        let free = find!("WlanFreeMemory", unsafe extern "system" fn(*const c_void));
        let close = find!("WlanCloseHandle", unsafe extern "system" fn(HANDLE, Reserved) -> u32);

        let (mut version, mut handle) = (0, HANDLE::default());
        let code = open(2, std::ptr::null(), &mut version, &mut handle);
        ensure!(code == 0, "service absent ou arrêté, code {code}");
        let me = Steady { handle: handle.0 as isize, close };
        let mut found: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        let code = list(handle, std::ptr::null(), &mut found);
        ensure!(code == 0 && !found.is_null(), "cartes illisibles, code {code}");
        let first = (&raw const (*found).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>();
        let mut done = 0;
        let mut refused = 0;
        for i in 0..(*found).dwNumberOfItems as usize {
            let card = &*first.add(i);
            // Une carte qui n'est reliée à rien refuse ce réglage.
            if card.isState == wlan_interface_state_connected {
                let on = 1i32;
                let id = card.InterfaceGuid;
                match set(handle, &id, wlan_intf_opcode_media_streaming_mode, size_of_val(&on) as u32, (&raw const on).cast(), std::ptr::null()) {
                    0 => done += 1,
                    code => refused = code,
                }
            }
        }
        free(found.cast());
        ensure!(done > 0, "aucune carte reliée, ou réglage refusé (code {refused})");
        Ok((me, done))
    }
}
