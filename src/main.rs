// SPDX-License-Identifier: BSD-2-Clause
//! asus-sleep-keyd - suspend on the ASUS N-KEY sleep key (Fn+F11).
//!
//! The acpi_asus_kbd_hid driver (acpi-asus-wmi.ko) maps N-KEY report 0x6c to
//! KEY_SLEEP and pushes it to the "N-KEY Device Keyboard" evdev device, but
//! nothing consumes it on FreeBSD. This daemon watches every evdev input
//! device and runs $ASUS_SLEEP_KEYD_HELPER (default
//! /usr/local/libexec/asus-s0ix-sleep) on a KEY_SLEEP press, which suspends
//! the machine through asus_s0ix (s2idle).
//!
//! Suspending invalidates the evdev fds (USB HID devices re-enumerate), so
//! the device set is rescanned periodically and after any read failure.
//!
//! If a KEY_SLEEP press can also wake the machine (queued USB HID report
//! arriving after resume), a short discard window after the helper returns
//! keeps the wake-press from immediately re-suspending the machine.
//!
//! Usage: asus-sleep-keyd [--debug]
//!   --debug  log every key event instead of triggering the helper

use std::fs::{File, Permissions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

const HELPER_PATH: &str = "/usr/local/libexec/asus-s0ix-sleep";
const PIDFILE: &str = "/var/run/asus-sleep-keyd.pid";
const SCAN_MAX: usize = 32;
const SCAN_INTERVAL: Duration = Duration::from_secs(2);
const DISCARD_WINDOW: Duration = Duration::from_secs(3);

// dev/evdev/input-event-codes.h
const EV_KEY: u16 = 0x01;
const KEY_SLEEP: u16 = 142;

/// Kernel evdev event; the timeval prefix fixes the 24-byte ABI on amd64.
#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    _time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

fn log(msg: &str) {
    eprintln!("{msg}");
    let c = std::ffi::CString::new(msg).unwrap_or_default();
    unsafe { libc::syslog(libc::LOG_NOTICE, c"%s".as_ptr(), c.as_ptr()) };
}

/// Classic double-fork daemonization: the parent exits immediately (so
/// rc.subr's start returns), the daemon detaches into its own session, and
/// stdio is redirected so no launcher session is held open.
fn daemonize(pidfile: &str) {
    unsafe {
        match libc::fork() {
            0 => {}
            -1 => std::process::exit(1),
            _ => std::process::exit(0),
        }
        if libc::setsid() == -1 {
            std::process::exit(1);
        }
        match libc::fork() {
            0 => {}
            -1 => std::process::exit(1),
            _ => std::process::exit(0),
        }
        if libc::chdir(c"/".as_ptr()) != 0 {
            std::process::exit(1);
        }
        libc::umask(0);
        let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if fd < 0 {
            std::process::exit(1);
        }
        libc::dup2(fd, libc::STDIN_FILENO);
        libc::dup2(fd, libc::STDOUT_FILENO);
        libc::dup2(fd, libc::STDERR_FILENO);
        if fd > libc::STDERR_FILENO {
            libc::close(fd);
        }
    }
    if let Err(e) = write_pidfile(pidfile) {
        log(&format!("cannot write {pidfile}: {e}"));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let debug = args.iter().skip(1).any(|a| a == "--debug");
    let helper = std::env::var("ASUS_SLEEP_KEYD_HELPER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| HELPER_PATH.to_string());

    if !debug {
        daemonize(PIDFILE);
    }

    unsafe {
        libc::openlog(
            c"asus-sleep-keyd".as_ptr(),
            libc::LOG_PID | libc::LOG_NDELAY,
            libc::LOG_DAEMON,
        );
    }
    log(&format!(
        "asus-sleep-keyd started (pid {}, debug={debug})",
        std::process::id()
    ));

    let mut watched: Vec<(String, File)> = Vec::new();
    let mut discard_until: Option<Instant> = None;
    let mut next_scan = Instant::now();

    loop {
        if Instant::now() >= next_scan {
            sync_devices(&mut watched);
            next_scan = Instant::now() + SCAN_INTERVAL;
        }
        if watched.is_empty() {
            std::thread::sleep(SCAN_INTERVAL);
            next_scan = Instant::now();
            continue;
        }

        let mut pfds: Vec<libc::pollfd> = watched
            .iter()
            .map(|(_, f)| libc::pollfd {
                fd: std::os::unix::io::AsRawFd::as_raw_fd(f),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let rc = unsafe {
            libc::poll(
                pfds.as_mut_ptr(),
                pfds.len() as libc::nfds_t,
                1000,
            )
        };
        if rc <= 0 {
            continue;
        }

        let mut stale = false;
        for (i, pfd) in pfds.iter().enumerate() {
            if pfd.revents & libc::POLLIN != 0 {
                let mut raw = [0u8; std::mem::size_of::<InputEvent>()];
                match watched[i].1.read(&mut raw) {
                    Ok(n) if n == raw.len() => {
                        handle_event(
                            parse_event(&raw),
                            &watched[i].0,
                            debug,
                            &helper,
                            &mut discard_until,
                        );
                    }
                    _ => stale = true,
                }
            }
            if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                stale = true;
            }
        }

        if stale {
            // Suspend/resume and hotplug re-enumerate the devices.
            watched.clear();
            next_scan = Instant::now();
        }
    }
}

fn handle_event(
    ev: InputEvent,
    path: &str,
    debug: bool,
    helper: &str,
    discard_until: &mut Option<Instant>,
) {
    if ev.type_ != EV_KEY {
        return;
    }
    if debug {
        log(&format!(
            "{path}: type={} code={} value={}",
            ev.type_, ev.code, ev.value
        ));
    }
    if ev.code != KEY_SLEEP || ev.value != 1 {
        return;
    }
    if debug {
        log(&format!("{path}: KEY_SLEEP press (debug: no trigger)"));
        return;
    }
    if in_discard(Instant::now(), *discard_until) {
        log("ignoring KEY_SLEEP within post-wake discard window");
        return;
    }

    log("KEY_SLEEP press: running helper");
    match Command::new(helper).status() {
        Ok(status) => {
            log(&format!("helper finished, status={status}"));
            *discard_until = Some(Instant::now() + DISCARD_WINDOW);
        }
        Err(e) => log(&format!("helper failed to start: {e}")),
    }
}

/// Rescan /dev/input/eventN (evdev instances match kern.evdev.input.N) and
/// reopen devices that appeared or were invalidated by suspend/resume.
fn sync_devices(watched: &mut Vec<(String, File)>) {
    let mut present = Vec::new();
    for i in 0..SCAN_MAX {
        if let Some(name) = device_name(i) {
            present.push((format!("/dev/input/event{i}"), name));
        }
    }

    watched.retain(|(path, _)| present.iter().any(|(p, _)| p == path));
    for (path, name) in present {
        if watched.iter().any(|(p, _)| *p == path) {
            continue;
        }
        match File::open(&path) {
            Ok(file) => {
                log(&format!("watching {path} ({name})"));
                watched.push((path, file));
            }
            Err(e) => log(&format!("cannot open {path} ({name}): {e}")),
        }
    }
}

fn device_name(idx: usize) -> Option<String> {
    let key = std::ffi::CString::new(format!("kern.evdev.input.{idx}.name")).ok()?;
    let mut buf = [0u8; 128];
    let mut len = buf.len();
    let rc = unsafe {
        libc::sysctlbyname(
            key.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let bytes = &buf[..len.min(buf.len())];
    let bytes = bytes.split(|b| *b == 0).next().unwrap_or(bytes);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

fn parse_event(raw: &[u8; std::mem::size_of::<InputEvent>()]) -> InputEvent {
    unsafe { std::ptr::read_unaligned(raw.as_ptr().cast::<InputEvent>()) }
}

fn in_discard(now: Instant, until: Option<Instant>) -> bool {
    matches!(until, Some(until) if now < until)
}

fn write_pidfile(path: &str) -> std::io::Result<()> {
    std::fs::write(path, format!("{}\n", std::process::id()))?;
    std::fs::set_permissions(path, Permissions::from_mode(0o644))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_abi_matches_kernel() {
        assert_eq!(std::mem::size_of::<InputEvent>(), 24);

        let ev = InputEvent {
            _time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_KEY,
            code: KEY_SLEEP,
            value: 1,
        };
        let raw: [u8; 24] = unsafe { std::mem::transmute(ev) };
        let back = parse_event(&raw);
        assert_eq!((back.type_, back.code, back.value), (EV_KEY, KEY_SLEEP, 1));
    }

    #[test]
    fn discard_window() {
        let now = Instant::now();
        assert!(in_discard(now, Some(now + Duration::from_secs(1))));
        assert!(!in_discard(now, Some(now - Duration::from_secs(1))));
        assert!(!in_discard(now, None));
    }
}
