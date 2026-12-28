//! Entrées brutes : contrairement à un filtre d'interception, elles ne ralentissent ni la souris ni le
//! clavier de la personne sur place.

use super::INJECTED_TAG;
use crate::presence::Sensor;
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::sync::mpsc::channel;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

thread_local!(static SENSOR: RefCell<Option<Sensor>> = const { RefCell::new(None) });

/// Fenêtre invisible qui reçoit les entrées brutes ; la fermer arrête la surveillance.
pub struct Watch(isize);

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: au pire la fenêtre n'existe plus et l'appel échoue.
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

pub(crate) fn watch(sensor: Sensor) -> Result<Watch> {
    let (ready, opened) = channel();
    std::thread::Builder::new().name("vifdesk-presence".into()).spawn(move || {
        SENSOR.set(Some(sensor));
        // Seul l'agent peut commencer sur l'écran de connexion.
        if super::agent::here() {
            super::attach_input_desktop();
        }
        // SAFETY: fenêtre créée et servie par ce seul thread.
        unsafe {
            let win = open();
            let ok = win.is_ok();
            let _ = ready.send(win.map(|w| Watch(w.0 as isize)));
            let mut m = MSG::default();
            while ok && GetMessageW(&mut m, None, 0, 0).as_bool() {
                DispatchMessageW(&m);
            }
        }
    })?;
    opened.recv().context("surveillance de la souris et du clavier")?
}

/// Souris, clavier, écran tactile et stylet (page et usage HID).
const SOURCES: [(u16, u16); 4] = [(1, 2), (1, 6), (0x0D, 4), (0x0D, 2)];

unsafe fn open() -> Result<HWND> {
    // SAFETY: chaînes statiques, structures complètes.
    unsafe {
        let module = GetModuleHandleW(None)?.into();
        let name = w!("VifdeskPresence");
        // Déjà enregistrée lors d'une session précédente : sans conséquence.
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module, lpszClassName: name, ..Default::default() });
        let style = WINDOW_STYLE(0);
        let win = CreateWindowExW(WINDOW_EX_STYLE(0), name, name, style, 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(module), None)?;
        for (i, (page, usage)) in SOURCES.into_iter().enumerate() {
            let d = RAWINPUTDEVICE { usUsagePage: page, usUsage: usage, dwFlags: RIDEV_INPUTSINK, hwndTarget: win };
            let r = RegisterRawInputDevices(&[d], size_of::<RAWINPUTDEVICE>() as u32);
            if i < 2 {
                r.context("entrées brutes refusées par Windows")?;
            }
        }
        Ok(win)
    }
}

unsafe extern "system" fn proc(win: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        // SAFETY: `l` est le descripteur fourni avec WM_INPUT.
        WM_INPUT => SENSOR.with_borrow_mut(|s| s.as_mut().map(|s| unsafe { input(s, HRAWINPUT(l.0 as _)) })).unwrap_or(()),
        WM_DESTROY => {
            for (page, usage) in SOURCES {
                let d = RAWINPUTDEVICE { usUsagePage: page, usUsage: usage, dwFlags: RIDEV_REMOVE, ..Default::default() };
                // SAFETY: structure complète.
                let _ = unsafe { RegisterRawInputDevices(&[d], size_of::<RAWINPUTDEVICE>() as u32) };
            }
            // SAFETY: appel sans pointeur.
            unsafe { PostQuitMessage(0) };
        }
        _ => {}
    }
    // SAFETY: transmission des paramètres reçus ; Windows y libère aussi l'entrée brute.
    unsafe { DefWindowProcW(win, m, w, l) }
}

unsafe fn input(s: &mut Sensor, h: HRAWINPUT) {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let header = size_of::<RAWINPUTHEADER>() as u32;
    // SAFETY: tampon de la taille annoncée ; une entrée plus grande est refusée par l'appel.
    let n = unsafe { GetRawInputData(h, RID_INPUT, Some((&raw mut raw).cast()), &mut size, header) };
    if n == u32::MAX {
        // Seuls les écrans tactiles et stylets dépassent la structure : c'est bien quelqu'un.
        return s.pressed();
    }
    // SAFETY: `dwType` indique le champ valide de l'union.
    unsafe {
        match RID_DEVICE_INFO_TYPE(raw.header.dwType) {
            RIM_TYPEMOUSE => {
                let m = raw.data.mouse;
                if m.ulExtraInformation as usize == INJECTED_TAG {
                } else if m.Anonymous.Anonymous.usButtonFlags != 0 {
                    s.pressed();
                } else {
                    s.moved();
                }
            }
            RIM_TYPEKEYBOARD => {
                if raw.data.keyboard.ExtraInformation as usize != INJECTED_TAG {
                    s.pressed();
                }
            }
            _ => s.pressed(),
        }
    }
}
