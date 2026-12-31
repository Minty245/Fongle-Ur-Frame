//! Fongle Ur Frame: makes an RTL8832CU Wi-Fi adapter work like the Steam Frame Wireless Adapter.
//!
//! Opening the program sets everything up. `service` is how Windows starts it after that.

mod driver;
mod service;
mod vr;
mod wlan;

use std::error::Error;
use std::ffi::OsStr;
use std::io::{Write, stdin, stdout};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::core::{HSTRING, PCWSTR};
use windows_registry::LOCAL_MACHINE;
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceDependency,
    ServiceErrorControl, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
    ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use driver::Adapter;
use wlan::Wlan;

const SERVICE: &str = "FongleUrFrame";
/// Deleting the service deletes these too.
const SETTINGS: &str = r"SYSTEM\CurrentControlSet\Services\FongleUrFrame\Parameters";

/// The adapter's settings from before setup, kept under `SETTINGS`.
const ORIGINAL: &str = "Original";

/// Adapters this has been tested with.
const TESTED: [(&str, &str); 1] = [("VID_0DB0&PID_991D", "MSI AXE5400")];

/// The USB ID of Valve's own adapter.
const VALVE_ADAPTER: &str = "VID_28DE&PID_2432";

const HELP: &str = "\
Usage:
  fongle-ur-frame                       set up, or change the hotspot name and password
  fongle-ur-frame --adapter 0BDA:C832   set up an untested RTL8832CU adapter, by its USB ID
  fongle-ur-frame uninstall             remove everything and restore the original driver";

type Outcome = Result<(), Box<dyn Error>>;

enum Event {
    Wake,
    Stop,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["service"] => {
            let _ = service::run();
            return;
        }
        [] => setup(None),
        ["--adapter", id] => setup(Some(id)),
        ["uninstall"] => uninstall(),
        _ => {
            println!("{HELP}");
            Ok(())
        }
    };
    if let Err(e) = result {
        println!("\nSTOPPED: {e}");
        if let Some(cause) = e.source() {
            println!("({cause})");
        }
    }
    let _ = ask("\nPress Enter to close.");
}

fn setup(untested: Option<&str>) -> Outcome {
    let usb_id = match untested {
        Some(id) => confirm_untested(id)?,
        None => TESTED
            .iter()
            .find(|(id, _)| Adapter::find(id).is_some())
            .map(|(id, _)| id.to_string())
            .ok_or(
                "No tested adapter is plugged in. The only tested one so far is the MSI AXE5400.",
            )?,
    };
    let mut adapter = Adapter::find(&usb_id).ok_or("That adapter isn't plugged in.")?;
    if !adapter.has_driver() {
        return Err("Install the adapter's own driver first. It may include power settings for your adapter, and uninstalling goes back to it.".into());
    }
    let inf = driver::find_in_steam()
        .ok_or("Valve's driver wasn't found. In your Steam library, install the tool \"Steam Frame Wireless Adapter Driver\".")?;

    println!("Use the hotspot name and password shown on the Frame.");
    let network = ask("Hotspot name: ")?;
    if network.is_empty() || network.len() > 32 {
        return Err("A hotspot name has 1 to 32 characters.".into());
    }
    let password = ask("Password (leave empty if this PC already has it saved): ")?;
    if !password.is_empty() && !(8..=63).contains(&password.len()) {
        return Err("A hotspot password has 8 to 63 characters.".into());
    }

    let valve = Adapter::find(VALVE_ADAPTER);
    let mut use_valve = false;
    if valve.is_some() {
        println!(
            "\nValve's own adapter is plugged in too. This program can use both: each time the Frame wakes up,"
        );
        println!(
            "it keeps the one with the stronger signal. Turn Valve's adapter off in Steam's settings for this."
        );
        use_valve = ask("Use both? Type yes or no: ")? == "yes";
    }

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let old = manager
        .open_service(SERVICE, ServiceAccess::ALL_ACCESS)
        .ok();
    if let Some(service) = &old {
        stop(service)?;
    }

    // Installed before the adapter is touched, so that uninstalling works even if a later step fails.
    let program = install_program()?;
    let info = ServiceInfo {
        name: SERVICE.into(),
        display_name: "Fongle Ur Frame".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: program,
        launch_arguments: vec!["service".into()],
        dependencies: vec![ServiceDependency::Service("WlanSvc".into())],
        account_name: None,
        account_password: None,
    };
    let service = match old {
        Some(service) => {
            service.change_config(&info)?;
            service
        }
        None => manager.create_service(&info, ServiceAccess::ALL_ACCESS)?,
    };
    let settings = LOCAL_MACHINE.create(SETTINGS)?;
    settings.set_string("Adapter", &usb_id)?;
    settings.set_string("Network", &network)?;
    if !password.is_empty() {
        settings.set_string("SavedNetwork", &network)?;
    }
    // Without Valve's adapter there was no question, so keep the last answer.
    if valve.is_some() {
        settings.set_u32("UseValveAdapter", use_valve as u32)?;
    }

    service
        .set_description("Connects the Wi-Fi adapter to the Steam Frame and turns on VR mode.")?;
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(60)
            };
            3
        ]),
    })?;
    service.set_failure_actions_on_non_crash_failures(true)?;

    if !adapter.has_valve_driver() {
        adapter
            .save_settings(&settings.create(ORIGINAL)?)
            .map_err(|e| format!("Could not save the adapter's settings: {e}"))?;
        println!("Installing Valve's driver. This can take a minute...");
        adapter
            .install_valve_driver(&inf)
            .map_err(|e| format!("Could not install the driver: {e}"))?;
    }
    // The change can give the adapter a new identity, so look it up again.
    let mut adapter = Adapter::find(&usb_id).ok_or("The adapter didn't come back after the driver change. Unplug it, plug it in and run this again.")?;
    if !adapter.has_valve_driver() {
        return Err("Windows didn't switch the adapter to Valve's driver.".into());
    }
    adapter
        .match_dongle()
        .map_err(|e| format!("Could not change the adapter's settings: {e}"))?;

    println!("Saving the hotspot...");
    let wlan = Wlan::open()?;
    save_hotspot(&wlan, &adapter, &network, &password)?;
    if let (true, Some(valve)) = (use_valve, valve) {
        save_hotspot(&wlan, &valve, &network, &password)
            .map_err(|e| format!("Valve's adapter: {e}"))?;
    }

    println!("Starting the service...");
    service.start::<&OsStr>(&[])?;
    println!("\nDone! The adapter now connects by itself whenever the Frame's hotspot is on.");
    println!(r"To see what it's doing, open C:\Program Files\Fongle Ur Frame\log.txt");
    Ok(())
}

fn confirm_untested(id: &str) -> Result<String, Box<dyn Error>> {
    let usb_id = parse_usb_id(id).ok_or("Write the USB ID like 0BDA:C832.")?;
    if usb_id.starts_with("VID_28DE") {
        return Err("That's Valve's own adapter. Steam already takes care of it.".into());
    }
    println!("This adapter is UNTESTED. Only go on if its chip is an RTL8832CU.");
    println!(
        "Valve's driver was made for Valve's adapter, so it may not work or may use the wrong power levels."
    );
    if ask("Type yes to go on: ")? != "yes" {
        return Err("Nothing was changed.".into());
    }
    Ok(usb_id)
}

fn parse_usb_id(id: &str) -> Option<String> {
    let (vendor, product) = id.split_once(':')?;
    let valid = |part: &str| part.len() == 4 && part.chars().all(|c| c.is_ascii_hexdigit());
    (valid(vendor) && valid(product)).then(|| format!("VID_{vendor}&PID_{product}").to_uppercase())
}

fn uninstall() -> Outcome {
    let settings = LOCAL_MACHINE
        .open(SETTINGS)
        .map_err(|_| "Fongle Ur Frame isn't installed.")?;
    let adapter = Adapter::find(&settings.get_string("Adapter")?);
    if adapter.is_none() {
        println!("The adapter isn't plugged in, so its original driver can't be restored.");
        if ask("Type yes to remove the rest anyway: ")? != "yes" {
            return Err("Nothing was changed. Plug the adapter in and try again.".into());
        }
    }

    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(SERVICE, ServiceAccess::ALL_ACCESS)?;
    stop(&service)?;

    if let Ok(network) = settings.get_string("SavedNetwork") {
        let wlan = Wlan::open()?;
        let valve =
            Adapter::find(VALVE_ADAPTER).filter(|_| settings.get_u32("UseValveAdapter") == Ok(1));
        for guid in [&adapter, &valve]
            .into_iter()
            .flatten()
            .filter_map(Adapter::guid)
        {
            let _ = wlan.delete_profile(&guid, &network);
        }
    }
    if let Some(mut adapter) = adapter {
        println!("Restoring the original driver. This can take a minute...");
        let result = adapter.restore_driver(settings.open(ORIGINAL).ok().as_ref());
        if result.is_err() || adapter.has_valve_driver() {
            println!(
                "Valve's driver is still on the adapter. Install the adapter's own driver from its manufacturer."
            );
            if let Err(e) = result {
                println!("({e})");
            }
        }
    }
    service.delete()?;

    remove_program()?;
    println!("\nDone! The service and its files were removed.");
    Ok(())
}

/// Windows saves networks for each adapter separately.
fn save_hotspot(wlan: &Wlan, adapter: &Adapter, network: &str, password: &str) -> Outcome {
    let guid = adapter
        .guid()
        .ok_or("Windows didn't give the adapter an ID.")?;
    retry("get the adapter ready", || wlan.allow_connecting(&guid))?;
    if !password.is_empty() {
        retry("save the hotspot", || {
            wlan.save_profile(&guid, network, password)
        })?;
    } else if !retry("look up the hotspot", || {
        wlan.use_saved_profile(&guid, network)
    })? {
        return Err(format!("\"{network}\" isn't saved on this PC for this adapter. Run this again and type the password.").into());
    }
    Ok(())
}

/// After the adapter restarts, Windows lists it before it accepts commands, so keep trying a while.
fn retry<T>(step: &str, action: impl Fn() -> windows::core::Result<T>) -> Result<T, String> {
    for _ in 0..30 {
        if let Ok(done) = action() {
            return Ok(done);
        }
        sleep(Duration::from_secs(1));
    }
    action().map_err(|e| {
        format!("Could not {step}: {e}\nCheck that Wi-Fi is on in Windows. If it is, unplug the adapter, plug it in and run this again.")
    })
}

/// Turning VR mode on can take 30 seconds, and the service only stops after that.
fn stop(service: &Service) -> Outcome {
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop()?;
    }
    for _ in 0..60 {
        if service.query_status()?.current_state == ServiceState::Stopped {
            return Ok(());
        }
        sleep(Duration::from_secs(1));
    }
    Err("The service didn't stop. Restart the PC and try again.".into())
}

fn program_folder() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or(r"C:\Program Files".into()))
        .join("Fongle Ur Frame")
}

/// Copies the program somewhere that only administrators can change, since the service runs it.
fn install_program() -> Result<PathBuf, Box<dyn Error>> {
    let folder = program_folder();
    let program = folder.join("fongle-ur-frame.exe");
    if !runs_from(&folder)? {
        std::fs::create_dir_all(&folder)?;
        std::fs::copy(std::env::current_exe()?, &program)?;
    }
    // Setting up again is how to give VR mode another chance after a crash.
    let _ = std::fs::remove_file(folder.join(service::VR_MARKER));
    Ok(program)
}

fn remove_program() -> Outcome {
    let folder = program_folder();
    if runs_from(&folder)? {
        // Windows can't delete a running program, but it can move it. Deleting it in place at the next
        // restart would also delete a new copy, if somebody sets it up again before that.
        let windows = std::env::var_os("SystemRoot").unwrap_or(r"C:\Windows".into());
        let moved = PathBuf::from(windows)
            .join(format!(r"Temp\fongle-ur-frame-{}.exe", std::process::id()));
        std::fs::rename(std::env::current_exe()?, &moved)?;
        unsafe {
            MoveFileExW(
                &HSTRING::from(moved.as_path()),
                PCWSTR::null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            )
        }?;
    }
    if folder.exists() {
        std::fs::remove_dir_all(&folder)?;
    }
    Ok(())
}

fn runs_from(folder: &Path) -> std::io::Result<bool> {
    let current = std::env::current_exe()?;
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    Ok(current
        .parent()
        .is_some_and(|parent| lower(parent) == lower(folder)))
}

fn ask(question: &str) -> std::io::Result<String> {
    print!("{question}");
    stdout().flush()?;
    let mut answer = String::new();
    stdin().read_line(&mut answer)?;
    Ok(answer.trim_end_matches(['\r', '\n']).to_string())
}

/// Reads the text at the start of a Windows buffer, up to the first zero.
fn text(wide: &[u16]) -> String {
    String::from_utf16_lossy(wide.split(|c| *c == 0).next().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_ids() {
        assert_eq!(
            parse_usb_id("0db0:991d").as_deref(),
            Some("VID_0DB0&PID_991D")
        );
        assert_eq!(parse_usb_id("0db0991d"), None);
        assert_eq!(parse_usb_id("0db0:991g"), None);
    }
}
