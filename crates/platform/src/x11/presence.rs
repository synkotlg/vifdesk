//! Événements bruts XInput 2 : ils disent de quel appareil ils viennent, ce qui écarte XTEST.

use super::connect;
use crate::presence::Sensor;
use anyhow::{ensure, Context, Result};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _, Device, XIEventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// L'autre bout est tenu par le thread : fermer celui-ci le réveille et l'arrête.
pub struct Watch(#[allow(dead_code)] UnixStream);

pub(crate) fn watch(sensor: Sensor) -> Result<Watch> {
    let (conn, screen) = connect()?;
    let v = conn.xinput_xi_query_version(2, 2)?.reply().context("extension XInput 2 absente")?;
    ensure!((v.major_version, v.minor_version) >= (2, 2), "XInput trop ancien");
    let all = conn.xinput_xi_query_device(Device::ALL)?.reply()?;
    let simulated: Vec<u16> = all
        .infos
        .iter()
        .filter(|d| String::from_utf8_lossy(&d.name).contains("XTEST"))
        .map(|d| d.deviceid)
        .collect();
    let mask = XIEventMask::RAW_KEY_PRESS
        | XIEventMask::RAW_BUTTON_PRESS
        | XIEventMask::RAW_MOTION
        | XIEventMask::RAW_TOUCH_BEGIN;
    let mask = xinput::EventMask { deviceid: Device::ALL_MASTER.into(), mask: vec![mask] };
    conn.xinput_xi_select_events(screen.root, &[mask])?.check()?;
    let (ours, theirs) = UnixStream::pair()?;
    std::thread::Builder::new().name("vifdesk-presence".into()).spawn(move || {
        if let Err(e) = follow(&conn, &theirs, &simulated, sensor) {
            log::warn!("surveillance de la souris et du clavier interrompue : {e:#}");
        }
    })?;
    Ok(Watch(ours))
}

fn follow(conn: &RustConnection, stop: &UnixStream, simulated: &[u16], mut s: Sensor) -> Result<()> {
    loop {
        while let Some(e) = conn.poll_for_event()? {
            match e {
                Event::XinputRawKeyPress(e) if !simulated.contains(&e.sourceid) => s.pressed(),
                Event::XinputRawButtonPress(e) if !simulated.contains(&e.sourceid) => s.pressed(),
                Event::XinputRawTouchBegin(e) if !simulated.contains(&e.sourceid) => s.pressed(),
                Event::XinputRawMotion(e) if !simulated.contains(&e.sourceid) => s.moved(),
                _ => {}
            }
        }
        conn.flush()?;
        let watch = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [watch(conn.stream().as_raw_fd()), watch(stop.as_raw_fd())];
        // SAFETY: deux descripteurs valides, détenus pendant l'appel.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if fds[1].revents != 0 {
            return Ok(());
        }
    }
}
