//! Windows' own Wi-Fi functions: connecting, saving the network and marking it Private.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::mpsc::Sender;

use windows::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE};
use windows::Win32::NetworkManagement::WiFi::*;
use windows::Win32::Networking::NetworkListManager::*;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::{Error, GUID, HRESULT, HSTRING, PCWSTR, PWSTR, Result};

use crate::{Event, text};

/// Steam uses the first adapter with one of these in its name.
const STEAM_LOOKS_FOR: [&str; 3] = [
    "Realtek 8832CU",
    "Realtek 8852CE",
    "Valve Software 802.11ax WLAN Adapter",
];

pub enum Link {
    Connected(String),
    Disconnected,
    /// Not there yet, or in the middle of connecting.
    Busy,
}

pub struct Wlan(HANDLE);

impl Wlan {
    pub fn open() -> Result<Self> {
        let (mut version, mut handle) = (0, HANDLE::default());
        check(unsafe { WlanOpenHandle(2, None, &mut version, &mut handle) })?;
        Ok(Self(handle))
    }

    /// Sends `Event::Wake` whenever an adapter connects, disconnects, or is plugged in or out.
    pub fn watch(&self, events: Sender<Event>) -> Result<()> {
        // Lives as long as the program, because Windows keeps using it.
        let events: *const Sender<Event> = Box::leak(Box::new(events));
        check(unsafe {
            WlanRegisterNotification(
                self.0,
                WLAN_NOTIFICATION_SOURCE_ACM,
                true,
                Some(on_change),
                Some(events.cast()),
                None,
                None,
            )
        })
    }

    fn adapters(&self) -> Result<Vec<WLAN_INTERFACE_INFO>> {
        let mut list = null_mut();
        unsafe {
            check(WlanEnumInterfaces(self.0, None, &mut list))?;
            let first = (&raw const (*list).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>();
            let all = std::slice::from_raw_parts(first, (*list).dwNumberOfItems as usize).to_vec();
            WlanFreeMemory(list.cast());
            Ok(all)
        }
    }

    /// Whether Valve's own adapter is plugged in too, and Steam could confuse ours with it.
    pub fn steam_could_mix_up(&self, ours: &GUID) -> bool {
        self.adapters().is_ok_and(|all| {
            let (ours, others): (Vec<_>, Vec<_>) =
                all.iter().partition(|a| a.InterfaceGuid == *ours);
            let matches = |a: &&WLAN_INTERFACE_INFO| {
                let name = text(&a.strInterfaceDescription);
                STEAM_LOOKS_FOR.iter().any(|part| name.contains(part))
            };
            ours.iter().any(matches) && others.iter().any(matches)
        })
    }

    pub fn link(&self, adapter: &GUID) -> Link {
        let state = self.adapters().ok().and_then(|all| {
            all.iter()
                .find(|a| a.InterfaceGuid == *adapter)
                .map(|a| a.isState)
        });
        if state == Some(wlan_interface_state_disconnected) {
            return Link::Disconnected;
        }
        if state != Some(wlan_interface_state_connected) {
            return Link::Busy;
        }
        let (mut size, mut data) = (0, null_mut::<c_void>());
        unsafe {
            if WlanQueryInterface(
                self.0,
                adapter,
                wlan_intf_opcode_current_connection,
                None,
                &mut size,
                &mut data,
                None,
            ) != 0
            {
                return Link::Busy;
            }
            let profile = text(&(*data.cast::<WLAN_CONNECTION_ATTRIBUTES>()).strProfileName);
            WlanFreeMemory(data);
            Link::Connected(profile)
        }
    }

    /// Only asks Windows to connect. The result arrives later as an event.
    pub fn connect(&self, adapter: &GUID, profile: &str) -> Result<()> {
        let profile = HSTRING::from(profile);
        let request = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(profile.as_ptr()),
            dot11BssType: dot11_BSS_type_infrastructure,
            ..Default::default()
        };
        check(unsafe { WlanConnect(self.0, adapter, &request, None) })
    }

    pub fn disconnect(&self, adapter: &GUID) -> Result<()> {
        check(unsafe { WlanDisconnect(self.0, adapter, None) })
    }

    /// The signal strength in dBm. Closer to 0 is stronger.
    pub fn signal(&self, adapter: &GUID) -> Result<i32> {
        let (mut size, mut data) = (0, null_mut::<c_void>());
        unsafe {
            check(WlanQueryInterface(
                self.0,
                adapter,
                wlan_intf_opcode_rssi,
                None,
                &mut size,
                &mut data,
                None,
            ))?;
            let signal = data.cast::<i32>().read();
            WlanFreeMemory(data);
            Ok(signal)
        }
    }

    /// Windows refuses every connection on an adapter while this is off, so turn it on if needed.
    /// Fails while the adapter is still starting.
    pub fn allow_connecting(&self, adapter: &GUID) -> Result<()> {
        const SETTING: WLAN_INTF_OPCODE = wlan_intf_opcode_autoconf_enabled;
        let (mut size, mut data) = (0, null_mut::<c_void>());
        unsafe {
            check(WlanQueryInterface(
                self.0, adapter, SETTING, None, &mut size, &mut data, None,
            ))?;
            let is_on = *data.cast::<i32>() != 0;
            WlanFreeMemory(data);
            if is_on {
                return Ok(());
            }
            let on = 1i32;
            check(WlanSetInterface(
                self.0,
                adapter,
                SETTING,
                4,
                (&raw const on).cast(),
                None,
            ))
        }
    }

    /// Returns false if this network isn't saved for the whole PC, which the service needs. If it is, this
    /// stops Windows from connecting to it by itself, because the service decides that.
    pub fn use_saved_profile(&self, adapter: &GUID, name: &str) -> Result<bool> {
        let (mut text, mut flags) = (PWSTR::null(), 0);
        let xml = unsafe {
            let code = WlanGetProfile(
                self.0,
                adapter,
                &HSTRING::from(name),
                None,
                &mut text,
                Some(&mut flags),
                None,
            );
            if code == ERROR_NOT_FOUND.0 {
                return Ok(false);
            }
            check(code)?;
            let xml = text.to_string().unwrap_or_default();
            WlanFreeMemory(text.0.cast());
            xml
        };
        if flags & WLAN_PROFILE_USER != 0 {
            return Ok(false);
        }
        const AUTO: &str = "<connectionMode>auto</connectionMode>";
        if xml.contains(AUTO) {
            self.set_profile(
                adapter,
                &xml.replace(AUTO, "<connectionMode>manual</connectionMode>"),
            )?;
        }
        Ok(true)
    }

    /// Windows encrypts and keeps the password. This program doesn't store it.
    pub fn save_profile(&self, adapter: &GUID, name: &str, password: &str) -> Result<()> {
        self.set_profile(adapter, &profile_xml(name, password))
    }

    fn set_profile(&self, adapter: &GUID, xml: &str) -> Result<()> {
        let mut reason = 0;
        check(unsafe {
            WlanSetProfile(
                self.0,
                adapter,
                0,
                &HSTRING::from(xml),
                PCWSTR(null()),
                true,
                None,
                &mut reason,
            )
        })
    }

    pub fn delete_profile(&self, adapter: &GUID, name: &str) -> Result<()> {
        check(unsafe { WlanDeleteProfile(self.0, adapter, &HSTRING::from(name), None) })
    }
}

/// Marks the adapter's current network as Private. Returns false if Windows hasn't listed it yet.
pub fn make_private(adapter: &GUID) -> Result<bool> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let manager: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
        let connections = manager.GetNetworkConnections()?;
        loop {
            let mut next = [None];
            let mut count = 0;
            connections.Next(&mut next, Some(&mut count))?;
            let Some(connection) = next[0].take() else {
                return Ok(false);
            };
            if connection.GetAdapterId()? == *adapter {
                let network = connection.GetNetwork()?;
                if network.GetCategory()? != NLM_NETWORK_CATEGORY_PRIVATE {
                    network.SetCategory(NLM_NETWORK_CATEGORY_PRIVATE)?;
                }
                return Ok(true);
            }
        }
    }
}

unsafe extern "system" fn on_change(data: *mut L2_NOTIFICATION_DATA, events: *mut c_void) {
    const CHANGES: [WLAN_NOTIFICATION_ACM; 4] = [
        wlan_notification_acm_connection_complete,
        wlan_notification_acm_disconnected,
        wlan_notification_acm_interface_arrival,
        wlan_notification_acm_interface_removal,
    ];
    unsafe {
        if CHANGES
            .iter()
            .any(|c| c.0 as u32 == (*data).NotificationCode)
        {
            let _ = (*events.cast::<Sender<Event>>()).send(Event::Wake);
        }
    }
}

fn profile_xml(name: &str, password: &str) -> String {
    let (name, password) = (escape(name), escape(password));
    format!(
        r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
<name>{name}</name>
<SSIDConfig><SSID><name>{name}</name></SSID><nonBroadcast>true</nonBroadcast></SSIDConfig>
<connectionType>ESS</connectionType>
<connectionMode>manual</connectionMode>
<MSM><security>
<authEncryption><authentication>WPA3SAE</authentication><encryption>AES</encryption><useOneX>false</useOneX></authEncryption>
<sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>{password}</keyMaterial></sharedKey>
</security></MSM>
</WLANProfile>"#
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn check(code: u32) -> Result<()> {
    match code {
        0 => Ok(()),
        1..=0xFFFF => Err(Error::from_hresult(HRESULT::from_components(1, 7, code))), // 7: an ordinary Windows error
        _ => Err(Error::from_hresult(HRESULT(code as i32))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_passwords_are_escaped() {
        let xml = profile_xml("a&b", "<pass>&word");
        assert!(xml.contains("<name>a&amp;b</name>"));
        assert!(xml.contains("<keyMaterial>&lt;pass&gt;&amp;word</keyMaterial>"));
    }
}
