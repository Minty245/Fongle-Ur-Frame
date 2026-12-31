//! Finding the adapter, putting Valve's driver on it, and undoing that.

use std::path::{Path, PathBuf};

use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::core::{Error, GUID, HSTRING, PCWSTR, Result};
use windows_registry::{Key, LOCAL_MACHINE};

use crate::text;

/// The driver's entries for this chip: one for a plain RTL8832CU adapter and one for Valve's own. They
/// use the same files and only differ in Valve's turning 2.4 GHz off, which `match_dongle` does too.
/// Both have the same name, so Windows may only list one of them.
const DRIVER_ENTRIES: [&str; 2] = [r"USB\VID_0BDA&PID_C832", r"USB\VID_28DE&PID_2432"];
const DRIVER_SERVICE: &str = "rtwlanuval";
const DRIVER_FOLDER: &str = r"steamapps\common\Steam Frame Wireless Adapter Driver";
const DRIVER_INF: &str = "netrtwlanuval.inf";

/// What Valve's own adapter uses.
const DONGLE_SETTINGS: [(&str, &str); 4] = [
    ("WifiProtocol_2g", "0"),        // 2.4 GHz off
    ("WifiProtocol_5g", "58"),       // 5 GHz on
    ("ForcedUsbMode", "0"),          // USB mode: Auto
    ("RegROAMSensitiveLevel", "80"), // roaming: Low
];
/// Steam finds Valve's own adapter by its name, so ours needs a different one.
const NAME: &str = "Fongle Ur Frame (RTL8832CU)";
/// Set to 8, this stops Windows from powering the adapter down.
const NO_POWER_DOWN: &str = "PnPCapabilities";

pub struct Adapter {
    list: HDEVINFO,
    device: SP_DEVINFO_DATA,
}

impl Adapter {
    /// Finds the plugged-in adapter with this USB ID, such as `VID_0DB0&PID_991D`.
    pub fn find(usb_id: &str) -> Option<Self> {
        let list = unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_NET),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT,
            )
        }
        .ok()?;
        let mut adapter = Self {
            list,
            device: SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            },
        };
        let wanted = format!(r"USB\{usb_id}");
        for index in 0.. {
            unsafe { SetupDiEnumDeviceInfo(list, index, &mut adapter.device) }.ok()?;
            let mut id = [0u16; 256];
            if unsafe { SetupDiGetDeviceInstanceIdW(list, &adapter.device, Some(&mut id), None) }
                .is_ok()
                && text(&id).to_uppercase().starts_with(&wanted)
            {
                return Some(adapter);
            }
        }
        None
    }

    fn property(&self, which: SETUP_DI_REGISTRY_PROPERTY) -> Option<String> {
        let mut bytes = [0u8; 512];
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.list,
                &self.device,
                which,
                None,
                Some(&mut bytes),
                None,
            )
        }
        .ok()?;
        let wide: Vec<u16> = bytes
            .as_chunks()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect();
        Some(text(&wide))
    }

    /// Where Windows keeps this adapter's driver settings.
    fn settings(&self) -> Result<Key> {
        let path = self.property(SPDRP_DRIVER).ok_or_else(Error::from_thread)?;
        LOCAL_MACHINE
            .options()
            .read()
            .write()
            .open(format!(r"SYSTEM\CurrentControlSet\Control\Class\{path}"))
    }

    pub fn has_driver(&self) -> bool {
        self.property(SPDRP_SERVICE).is_some()
    }

    pub fn has_valve_driver(&self) -> bool {
        self.property(SPDRP_SERVICE)
            .is_some_and(|s| s.eq_ignore_ascii_case(DRIVER_SERVICE))
    }

    /// The ID that Windows' Wi-Fi functions use for this adapter.
    pub fn guid(&self) -> Option<GUID> {
        let id = self.settings().ok()?.get_string("NetCfgInstanceId").ok()?;
        GUID::try_from(id.trim_matches(['{', '}'])).ok()
    }

    /// The DLL that belongs to the driver this adapter is using.
    pub fn dll(&self) -> Result<PathBuf> {
        let inf = HSTRING::from(self.settings()?.get_string("InfPath")?);
        let mut path = [0u16; 512];
        unsafe { SetupGetInfDriverStoreLocationW(&inf, None, PCWSTR::null(), &mut path, None) }?;
        Ok(Path::new(&text(&path)).with_file_name("RealtekWiFi64.dll"))
    }

    /// Does the same as Device Manager's "Have Disk", without changing the signed driver files.
    pub fn install_valve_driver(&mut self, inf: &Path) -> Result<()> {
        // Windows checks the driver's signature here and keeps its own copy.
        let mut copy = [0u16; 512];
        unsafe {
            SetupCopyOEMInfW(
                &HSTRING::from(inf),
                PCWSTR::null(),
                SPOST_PATH,
                SP_COPY_STYLE(0),
                Some(&mut copy),
                None,
                None,
            )
        }?;

        let mut options = SP_DEVINSTALL_PARAMS_W {
            cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32,
            ..Default::default()
        };
        unsafe {
            SetupDiGetDeviceInstallParamsW(self.list, Some(&self.device), &mut options)?;
            options.Flags |= DI_ENUMSINGLEINF;
            options.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
            options.DriverPath.copy_from_slice(&copy[..260]);
            SetupDiSetDeviceInstallParamsW(self.list, Some(&self.device), &options)?;
            SetupDiBuildDriverInfoList(self.list, Some(&mut self.device), SPDIT_CLASSDRIVER)?;
        }
        for index in 0.. {
            let mut driver = SP_DRVINFO_DATA_V2_W {
                cbSize: size_of::<SP_DRVINFO_DATA_V2_W>() as u32,
                ..Default::default()
            };
            // Fails with "no more items" if the entry isn't in this driver.
            unsafe {
                SetupDiEnumDriverInfoW(
                    self.list,
                    Some(&self.device),
                    SPDIT_CLASSDRIVER,
                    index,
                    &mut driver,
                )
            }?;
            if self
                .driver_entry(&driver)
                .is_some_and(|id| DRIVER_ENTRIES.contains(&id.to_uppercase().as_str()))
            {
                return self.install(Some(&driver));
            }
        }
        unreachable!()
    }

    /// Copies the settings that `match_dongle` changes, so that uninstalling can put them back.
    pub fn save_settings(&self, to: &Key) -> Result<()> {
        let settings = self.settings()?;
        for name in changed_settings() {
            match settings.get_value(name) {
                Ok(value) => to.set_value(name, &value)?,
                Err(_) => drop(to.remove_value(name)),
            }
        }
        Ok(())
    }

    /// Goes back to the driver that Windows considers the best match, which is the manufacturer's, and to
    /// the settings from `save_settings`.
    pub fn restore_driver(&mut self, saved: Option<&Key>) -> Result<()> {
        let _ = self.rename(None);
        self.install(None)?;
        // Valve's driver leaves its own defaults behind, so installing the other driver isn't enough.
        let settings = self.settings()?;
        for name in changed_settings() {
            match saved.map(|saved| saved.get_value(name)) {
                Some(Ok(value)) => settings.set_value(name, &value)?,
                // Nothing was saved if Valve's driver was already there before this program.
                None if name == "WifiProtocol_2g" => settings.set_string(name, "45")?, // 2.4 GHz on
                _ => drop(settings.remove_value(name)),
            }
        }
        self.restart()
    }

    fn install(&self, driver: Option<*const SP_DRVINFO_DATA_V2_W>) -> Result<()> {
        // Passing `restart` stops Windows from showing its own restart window.
        let mut restart = Default::default();
        unsafe {
            DiInstallDevice(
                None,
                self.list,
                &self.device,
                driver,
                DIINSTALLDEVICE_FLAGS(0),
                Some(&mut restart),
            )
        }?;
        if restart.as_bool() {
            println!("Windows says a PC restart is needed to finish changing the driver.");
        }
        Ok(())
    }

    /// The hardware ID that a driver entry was written for.
    fn driver_entry(&self, driver: &SP_DRVINFO_DATA_V2_W) -> Option<String> {
        #[repr(C)]
        struct Detail {
            data: SP_DRVINFO_DETAIL_DATA_W,
            more: [u16; 2048], // the hardware IDs run on past the end of `data`
        }
        let mut detail = Detail {
            data: Default::default(),
            more: [0; 2048],
        };
        detail.data.cbSize = size_of::<SP_DRVINFO_DETAIL_DATA_W>() as u32;
        let size = size_of::<Detail>() as u32;
        unsafe {
            let start = (&raw mut detail).cast::<SP_DRVINFO_DETAIL_DATA_W>();
            SetupDiGetDriverInfoDetailW(
                self.list,
                Some(&self.device),
                driver,
                Some(start),
                size,
                None,
            )
            .ok()?;
            let ids = (&raw const (*start).HardwareID).cast::<u16>();
            Some(text(std::slice::from_raw_parts(ids, 1024)))
        }
    }

    /// Uses the same driver settings as Valve's adapter. Everything else is left alone, including
    /// any transmit power tables from the manufacturer's driver.
    pub fn match_dongle(&mut self) -> Result<()> {
        let settings = self.settings()?;
        for (name, value) in DONGLE_SETTINGS {
            settings.set_string(name, value)?;
        }
        settings.set_u32(NO_POWER_DOWN, 8)?;
        let name: Vec<u8> = NAME
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        self.rename(Some(&name))?;
        self.restart()
    }

    fn rename(&mut self, name: Option<&[u8]>) -> Result<()> {
        unsafe {
            SetupDiSetDeviceRegistryPropertyW(self.list, &mut self.device, SPDRP_FRIENDLYNAME, name)
        }
    }

    fn restart(&self) -> Result<()> {
        let change = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: DICS_PROPCHANGE,
            Scope: DICS_FLAG_CONFIGSPECIFIC,
            HwProfile: 0,
        };
        let size = size_of::<SP_PROPCHANGE_PARAMS>() as u32;
        unsafe {
            SetupDiSetClassInstallParamsW(
                self.list,
                Some(&self.device),
                Some((&raw const change).cast()),
                size,
            )?;
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, self.list, Some(&self.device))
        }
    }
}

fn changed_settings() -> impl Iterator<Item = &'static str> {
    DONGLE_SETTINGS
        .iter()
        .map(|(name, _)| *name)
        .chain([NO_POWER_DOWN])
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.list) };
    }
}

/// Looks for the driver in every Steam library on this PC.
pub fn find_in_steam() -> Option<PathBuf> {
    let steam = LOCAL_MACHINE
        .open(r"SOFTWARE\WOW6432Node\Valve\Steam")
        .ok()?
        .get_string("InstallPath")
        .ok()?;
    let libraries =
        std::fs::read_to_string(Path::new(&steam).join(r"steamapps\libraryfolders.vdf"))
            .unwrap_or_default();
    std::iter::once(steam)
        .chain(library_paths(&libraries))
        .map(|library| Path::new(&library).join(DRIVER_FOLDER).join(DRIVER_INF))
        .find(|inf| inf.is_file())
}

fn library_paths(vdf: &str) -> Vec<String> {
    vdf.lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("\"path\"")?
                .trim()
                .strip_prefix('"')?
                .strip_suffix('"')
        })
        .map(|path| path.replace(r"\\", r"\"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_steam_libraries() {
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t\t\"label\"\t\t\"\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\Games\"\n\t}\n}";
        assert_eq!(
            library_paths(vdf),
            [r"C:\Program Files (x86)\Steam", r"D:\Games"]
        );
    }
}
