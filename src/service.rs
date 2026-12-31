//! The background service: connect to the Frame, turn VR mode on, and turn it off again after.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::GUID;
use windows_registry::LOCAL_MACHINE;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use crate::driver::Adapter;
use crate::vr::VrMode;
use crate::wlan::{Link, Wlan, make_private};
use crate::{Event, SERVICE, SETTINGS, VALVE_ADAPTER};

/// How often to try the Frame while it's off or asleep.
const RETRY: Duration = Duration::from_secs(30);
/// How long to look after a new connection, since Windows takes a moment to set it up. After this the
/// service does nothing at all until the connection ends.
const SETTLE: Duration = Duration::from_secs(30);
const SETTLE_CHECK: Duration = Duration::from_secs(3);
const VR_TRIES: u32 = 3;
/// How long to wait for the second adapter before settling for the first.
const COMPARE: Duration = Duration::from_secs(10);
const COMPARE_CHECK: Duration = Duration::from_secs(1);
/// How often to send the weaker adapter away again, if Windows keeps reconnecting it.
const SEND_AWAY_TRIES: u32 = 3;
/// This file exists while VR mode is new. If it's still there at the next start, something crashed, and
/// VR mode stays off instead of crashing the PC again and again.
pub const VR_MARKER: &str = "vr-mode-is-starting";

define_windows_service!(entry_point, main);

pub fn run() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE, entry_point)
}

fn main(_: Vec<OsString>) {
    let mut log = Log::new();
    let (events, inbox) = channel();
    let stop = events.clone();
    let handler = service_control_handler::register(SERVICE, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop.send(Event::Stop);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    });
    let status = match handler {
        Ok(status) => status,
        Err(e) => return log.line(format_args!("Could not start: {e}")),
    };
    let report = |state, accept, exit| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(exit),
            checkpoint: 0,
            wait_hint: Duration::ZERO,
            process_id: None,
        });
    };
    report(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        0,
    );
    let result = Worker::new(events, &mut log).map(|mut worker| worker.run(&inbox));
    if let Err(e) = &result {
        log.line(format_args!("Stopped: {e}"));
    }
    // An error code makes Windows start the service again.
    report(
        ServiceState::Stopped,
        ServiceControlAccept::empty(),
        result.is_err() as u32,
    );
}

/// An adapter that the service may use, whether or not it's plugged in.
struct Choice {
    usb_id: String,
    name: &'static str,
}

/// A `Choice` that is plugged in right now.
struct Present {
    index: usize,
    adapter: Adapter,
    guid: GUID,
    link: Link,
}

impl Present {
    fn is_on(&self, network: &str) -> bool {
        matches!(&self.link, Link::Connected(name) if name == network)
    }
}

/// What is known about the current connection to the Frame.
struct Session {
    guid: GUID,
    since: Instant,
    vr_on: bool,
    vr_tries: u32,
    sent_away: u32,
}

struct Worker<'a> {
    log: &'a mut Log,
    wlan: Wlan,
    choices: Vec<Choice>,
    network: String,
    vr: Option<VrMode>,
    session: Option<Session>,
    last_try: Option<Instant>,
    /// Which of the `choices` to try first the next time.
    next: usize,
    /// Set while waiting for the second adapter to connect, to compare the two.
    compare_until: Option<Instant>,
    marker: PathBuf,
    vr_crashed: bool,
}

impl<'a> Worker<'a> {
    fn new(events: Sender<Event>, log: &'a mut Log) -> windows::core::Result<Self> {
        let settings = LOCAL_MACHINE.open(SETTINGS)?;
        let wlan = Wlan::open()?;
        wlan.watch(events)?;
        let network = settings.get_string("Network")?;
        log.line(format_args!("Started. Looking for \"{network}\"."));
        let marker = std::env::current_exe()
            .unwrap_or_default()
            .with_file_name(VR_MARKER);
        let vr_crashed = marker.exists();
        if vr_crashed {
            log.line("VR mode stays off, because the PC or this service crashed right after turning it on. Run setup again to retry.");
        }
        let mut choices = vec![Choice {
            usb_id: settings.get_string("Adapter")?,
            name: "your adapter",
        }];
        if settings.get_u32("UseValveAdapter").unwrap_or(0) == 1 {
            choices.push(Choice {
                usb_id: VALVE_ADAPTER.into(),
                name: "Valve's adapter",
            });
        }
        Ok(Self {
            log,
            wlan,
            choices,
            network,
            vr: None,
            session: None,
            last_try: None,
            next: 0,
            compare_until: None,
            marker,
            vr_crashed,
        })
    }

    fn run(&mut self, inbox: &Receiver<Event>) {
        loop {
            // With nothing to wait for, sleep until Windows reports a change.
            let event = match self.step() {
                Some(wait) => inbox.recv_timeout(wait),
                None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(Event::Wake) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.end_session();
        self.log.line("Stopped.");
    }

    /// Does whatever is needed now, and returns how long to wait before looking again.
    fn step(&mut self) -> Option<Duration> {
        let present = self.present();
        if let Some(session) = &self.session {
            let current = present
                .iter()
                .find(|p| p.guid == session.guid && p.is_on(&self.network));
            if let Some(current) = current {
                return self.look_after(current, &present);
            }
            self.end_session();
        }

        let connected: Vec<&Present> = present.iter().filter(|p| p.is_on(&self.network)).collect();
        if connected.is_empty() {
            self.compare_until = None;
            return self.try_to_connect(&present);
        }
        // An adapter that's connected to something else is in somebody else's use, so leave it alone.
        let other = present
            .iter()
            .find(|p| !matches!(p.link, Link::Connected(_)));
        if let Some(other) = other {
            match (self.compare_until, &other.link) {
                (None, Link::Disconnected) => {
                    self.compare_until = Some(Instant::now() + COMPARE);
                    let _ = self.wlan.connect(&other.guid, &self.network);
                    return Some(COMPARE_CHECK);
                }
                (Some(until), _) if Instant::now() < until => return Some(COMPARE_CHECK),
                // It took too long, or it can't be used right now.
                _ => {}
            }
        }
        self.compare_until = None;
        let best = self.strongest(&connected);
        self.next = (best.index + 1) % self.choices.len();
        self.session = Some(Session {
            guid: best.guid,
            since: Instant::now(),
            vr_on: false,
            vr_tries: if self.vr_crashed { VR_TRIES } else { 0 },
            sent_away: 0,
        });
        let name = self.choices[best.index].name;
        self.log
            .line(format_args!("Connected to the Frame with {name}."));
        if self.wlan.steam_could_mix_up(&best.guid) && self.choices.len() == 1 {
            self.log.line("Steam may use this adapter instead of Valve's own, because they have the same name.");
        }
        self.look_after(best, &present)
    }

    fn present(&self) -> Vec<Present> {
        let find = |(index, choice): (usize, &Choice)| {
            let adapter = Adapter::find(&choice.usb_id)?;
            let guid = adapter.guid()?;
            let link = self.wlan.link(&guid);
            Some(Present {
                index,
                adapter,
                guid,
                link,
            })
        };
        self.choices.iter().enumerate().filter_map(find).collect()
    }

    /// Tries one adapter at a time and takes turns, since the Frame may only be in reach of one of them.
    fn try_to_connect(&mut self, present: &[Present]) -> Option<Duration> {
        let count = self.choices.len();
        let next = present
            .iter()
            .filter(|p| matches!(p.link, Link::Disconnected))
            .min_by_key(|p| (p.index + count - self.next) % count);
        // Windows reports it when an adapter changes, so there's no need to look sooner.
        let Some(next) = next else { return Some(RETRY) };
        if self.steam_is_using_valves() {
            self.log
                .line("Waiting, because Steam is using Valve's adapter.");
            return None;
        }
        let wait = self
            .last_try
            .map_or(Duration::ZERO, |t| RETRY.saturating_sub(t.elapsed()));
        if !wait.is_zero() {
            return Some(wait);
        }
        self.last_try = Some(Instant::now());
        self.next = (next.index + 1) % count;
        if let Err(e) = self.wlan.connect(&next.guid, &self.network) {
            self.log.line(format_args!("Could not try to connect: {e}"));
        }
        Some(RETRY)
    }

    /// Then the Frame uses the hotspot that Steam manages, and looking for the other one is pointless.
    fn steam_is_using_valves(&self) -> bool {
        Adapter::find(VALVE_ADAPTER)
            .and_then(|adapter| adapter.guid())
            .is_some_and(|guid| matches!(self.wlan.link(&guid), Link::Connected(name) if name != self.network))
    }

    fn strongest<'p>(&mut self, connected: &[&'p Present]) -> &'p Present {
        if let [only] = connected {
            return only;
        }
        // Readings jump around, so add up a few. A missing one counts as a very weak signal.
        const READINGS: i32 = 4;
        let mut totals = vec![0; connected.len()];
        for _ in 0..READINGS {
            sleep(Duration::from_millis(500));
            for (total, p) in totals.iter_mut().zip(connected) {
                *total += self.wlan.signal(&p.guid).unwrap_or(-100);
            }
        }
        let mut best = 0;
        for (i, p) in connected.iter().enumerate() {
            let name = self.choices[p.index].name;
            self.log.line(format_args!(
                "Signal of {name}: {} dBm.",
                totals[i] / READINGS
            ));
            if totals[i] > totals[best] {
                best = i;
            }
        }
        connected[best]
    }

    fn look_after(&mut self, current: &Present, present: &[Present]) -> Option<Duration> {
        let Some(session) = &mut self.session else {
            return Some(RETRY);
        };
        // Two adapters on the same hotspot share its channel, and only slow each other down.
        for other in present {
            if other.guid != current.guid
                && other.is_on(&self.network)
                && session.sent_away < SEND_AWAY_TRIES
            {
                session.sent_away += 1;
                if let Err(e) = self.wlan.disconnect(&other.guid) {
                    self.log
                        .line(format_args!("Could not disconnect the other adapter: {e}"));
                }
            }
        }
        let private = make_private(&current.guid);
        if !session.vr_on && session.vr_tries < VR_TRIES {
            session.vr_tries += 1;
            // Has to be on the disk before a crash can happen.
            let marked = File::create(&self.marker).and_then(|file| file.sync_all());
            if let Err(e) = marked {
                self.log.line(format_args!(
                    "Could not write {}: {e}",
                    self.marker.display()
                ));
            }
            match start_vr(&mut self.vr, &current.adapter, &current.guid) {
                Ok(()) => {
                    session.vr_on = true;
                    self.log.line("VR mode is on.");
                }
                Err(e) => self.log.line(format_args!("VR mode is off: {e}")),
            }
        }
        if session.since.elapsed() < SETTLE || (!session.vr_on && session.vr_tries < VR_TRIES) {
            return Some(SETTLE_CHECK);
        }
        self.vr_survived();
        match private {
            Ok(true) => {}
            Ok(false) => self
                .log
                .line("Could not make the network Private: Windows doesn't list it."),
            Err(e) => self
                .log
                .line(format_args!("Could not make the network Private: {e}")),
        }
        None
    }

    fn vr_survived(&self) {
        if !self.vr_crashed {
            let _ = std::fs::remove_file(&self.marker);
        }
    }

    fn end_session(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        if let (true, Some(vr)) = (session.vr_on, &self.vr) {
            vr.stop();
        }
        self.vr_survived();
        self.log.line("Disconnected from the Frame.");
    }
}

fn start_vr(vr: &mut Option<VrMode>, adapter: &Adapter, guid: &GUID) -> Result<(), String> {
    if !adapter.has_valve_driver() {
        return Err("Valve's driver isn't on the adapter. Run setup again.".into());
    }
    if vr.is_none() {
        *vr = Some(VrMode::load(&adapter.dll().map_err(|e| e.to_string())?)?);
    }
    vr.as_ref().unwrap().start(guid)
}

/// A short log next to the program, started fresh each time the service starts.
struct Log {
    file: Option<File>,
    last: String,
}

impl Log {
    fn new() -> Self {
        let path = std::env::current_exe().map(|exe| exe.with_file_name("log.txt"));
        Self {
            file: path.and_then(File::create).ok(),
            last: String::new(),
        }
    }

    /// Skips a message that repeats the one before it, so the log can't fill up.
    fn line(&mut self, message: impl Display) {
        let message = message.to_string();
        if message == self.last {
            return;
        }
        if let Some(file) = &mut self.file {
            let t = unsafe { GetLocalTime() };
            let _ = writeln!(
                file,
                "{}-{:02}-{:02} {:02}:{:02}:{:02}  {message}",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
            );
        }
        self.last = message;
    }
}
