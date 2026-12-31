//! The background service: connect to the Frame, turn VR mode on, and turn it off again after.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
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
use crate::{Event, SERVICE, SETTINGS};

/// How often to try the Frame while it's off or asleep.
const RETRY: Duration = Duration::from_secs(30);
/// How long to look after a new connection, since Windows takes a moment to set it up. After this the
/// service does nothing at all until the connection ends.
const SETTLE: Duration = Duration::from_secs(30);
const SETTLE_CHECK: Duration = Duration::from_secs(3);
const VR_TRIES: u32 = 3;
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

/// What is known about the current connection to the Frame.
struct Session {
    since: Instant,
    vr_on: bool,
    vr_tries: u32,
}

struct Worker<'a> {
    log: &'a mut Log,
    wlan: Wlan,
    usb_id: String,
    network: String,
    vr: Option<VrMode>,
    session: Option<Session>,
    last_try: Option<Instant>,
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
        Ok(Self {
            log,
            wlan,
            usb_id: settings.get_string("Adapter")?,
            network,
            vr: None,
            session: None,
            last_try: None,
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
        let Some((adapter, guid)) =
            Adapter::find(&self.usb_id).and_then(|a| a.guid().map(|g| (a, g)))
        else {
            self.end_session();
            return Some(RETRY);
        };
        match self.wlan.link(&guid) {
            Link::Connected(network) if network == self.network => self.look_after(&adapter, &guid),
            // Connected to something else, so somebody is using the adapter. Leave it alone.
            Link::Connected(_) => {
                self.end_session();
                None
            }
            // Windows reports it when the adapter is done, so there's no need to look sooner.
            Link::Busy => {
                self.end_session();
                Some(RETRY)
            }
            Link::Disconnected => {
                self.end_session();
                let wait = self
                    .last_try
                    .map_or(Duration::ZERO, |t| RETRY.saturating_sub(t.elapsed()));
                if !wait.is_zero() {
                    return Some(wait);
                }
                self.last_try = Some(Instant::now());
                if let Err(e) = self.wlan.connect(&guid, &self.network) {
                    self.log.line(format_args!("Could not try to connect: {e}"));
                }
                Some(RETRY)
            }
        }
    }

    fn look_after(&mut self, adapter: &Adapter, guid: &GUID) -> Option<Duration> {
        if self.session.is_none() {
            self.log.line("Connected to the Frame.");
        }
        let session = self.session.get_or_insert_with(|| Session {
            since: Instant::now(),
            vr_on: false,
            vr_tries: if self.vr_crashed { VR_TRIES } else { 0 },
        });
        let private = make_private(guid);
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
            match start_vr(&mut self.vr, &self.wlan, adapter, guid) {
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

fn start_vr(
    vr: &mut Option<VrMode>,
    wlan: &Wlan,
    adapter: &Adapter,
    guid: &GUID,
) -> Result<(), String> {
    if !adapter.has_valve_driver() {
        return Err(
            "Valve's driver isn't on the adapter. Run setup again, once for each USB port you use."
                .into(),
        );
    }
    if wlan.dll_could_pick_another(guid) {
        return Err(
            "another Realtek adapter is plugged in, such as Valve's own. Unplug it to use VR mode."
                .into(),
        );
    }
    if vr.is_none() {
        *vr = Some(VrMode::load(&adapter.dll().map_err(|e| e.to_string())?)?);
    }
    vr.as_ref().unwrap().start()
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
