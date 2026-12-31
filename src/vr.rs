//! Valve's "VR mode", switched on through the RealtekWiFi64.dll that comes with the driver.

use std::ffi::{CString, c_char, c_void};
use std::path::Path;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HSTRING, PCSTR, s};

/// How long to keep trying to send a late packet. Steam uses 3. At 6, far fewer frames are lost.
const PACKET_LIFETIME_MS: u32 = 6;
/// The fastest Wi-Fi rate step to use. Steam uses 9. Lower is slower but sturdier.
const MAX_RATE_STEP: u32 = 7;

#[repr(C)]
struct InitArgs {
    mode: i32,        // 1: the adapter is the client and the Frame is the hotspot
    config_type: i32, // 1: `config` is JSON text
    config: *const c_char,
}

type Callback = extern "C" fn(u32, *mut c_void, u32);
type Initialize = unsafe extern "C" fn(*mut InitArgs, Callback) -> i32;
type Configure = unsafe extern "C" fn(i32) -> i32;
type Query = unsafe extern "C" fn(*mut i32) -> i32;
type Uninitialize = unsafe extern "C" fn() -> i32;

extern "C" fn ignore_event(_: u32, _: *mut c_void, _: u32) {}

pub struct VrMode {
    initialize: Initialize,
    configure: Configure,
    query: Query,
    uninitialize: Uninitialize,
    config: CString,
}

impl VrMode {
    /// The DLL stays loaded until the program ends, because it runs threads of its own.
    pub fn load(dll: &Path) -> Result<Self, String> {
        unsafe {
            let module = LoadLibraryW(&HSTRING::from(dll))
                .map_err(|e| format!("could not load {}: {e}", dll.display()))?;
            Ok(Self {
                initialize: std::mem::transmute::<*const c_void, Initialize>(find(
                    module,
                    s!("Initialize"),
                )?),
                configure: std::mem::transmute::<*const c_void, Configure>(find(
                    module,
                    s!("VRFeatureConfig"),
                )?),
                query: std::mem::transmute::<*const c_void, Query>(find(
                    module,
                    s!("VRFeatureQuery"),
                )?),
                uninitialize: std::mem::transmute::<*const c_void, Uninitialize>(find(
                    module,
                    s!("Uninitialize"),
                )?),
                config: CString::new(config()).unwrap(),
            })
        }
    }

    /// Can take about 30 seconds if the driver isn't ready.
    pub fn start(&self) -> Result<(), String> {
        let mut args = InitArgs {
            mode: 1,
            config_type: 1,
            config: self.config.as_ptr(),
        };
        let mut state = -1;
        unsafe {
            let code = (self.initialize)(&mut args, ignore_event);
            if code != 0 {
                return Err(format!("the driver refused to start VR mode (code {code})"));
            }
            let on = (self.configure)(1);
            let asked = (self.query)(&mut state);
            if on != 0 || asked != 0 || state != 1 {
                self.stop();
                return Err(format!(
                    "VR mode did not turn on (codes {on} and {asked}, state {state})"
                ));
            }
        }
        Ok(())
    }

    /// Turns VR mode off and puts the driver's normal settings back.
    pub fn stop(&self) {
        unsafe { (self.uninitialize)() };
    }
}

unsafe fn find(module: HMODULE, name: PCSTR) -> Result<*const c_void, String> {
    match unsafe { GetProcAddress(module, name) } {
        Some(f) => Ok(f as *const c_void),
        None => Err("this version of RealtekWiFi64.dll is missing a function".into()),
    }
}

/// Steam's settings for its own adapter, apart from the two constants above.
///
/// - Every value has to be text.
/// - Steam works out PD_THR while running. -75 is the value reported for SteamOS.
/// - Steam leaves out TX_RETRY_LMT, EDCCA, CSI and AMPDU max_duration. The DLL then sends the
///   driver whatever was in memory, so they are always set here. EDCCA (listening before
///   transmitting) must stay on.
fn config() -> String {
    let steps = (1u32 << (MAX_RATE_STEP + 1)) - 1;
    let rates = steps | steps << 12; // 12 bits for each of the two streams
    let edca = r#"{"cwmax":"7","cwmin":"3","aifsn":"1","txop":"2000"}"#;
    [
        r#"{"demoapp":{"sdk_profile":"1"},"PD_THR":{"threshold":"-75"},"#,
        &format!(r#""EDCA_BE":{edca},"EDCA_BK":{edca},"EDCA_VI":{edca},"EDCA_VO":{edca},"#),
        &format!(r#""TX_MCS_MASK":{{"mask":"{rates:x}"}},"#),
        &format!(r#""TX_LIFE_TIME":{{"time_ms":"{PACKET_LIFETIME_MS}"}},"#),
        r#""TX_RETRY_TABLE":{"table":"11111111"},"TX_RETRY_LMT":{"num":"0"},"#,
        r#""TX_RETRY_LMT_SP":{"num":"48"},"RX_REORDER":{"timeout_ms":"10"},"#,
        r#""AMPDU":{"max_num":"16","max_duration":"0"},"AMSDU":{"max_num":"2"},"#,
        r#""BCN_RPT":{"op_ch":"100","band_width":"CHANNEL_WIDTH_80","band_type":"BAND_ON_5G","#,
        r#""bcn_per":"0","chlist":"36,149","ch_cnt":"2"},"NAV_PADDING":{"vi":"16"},"#,
        r#""SPATIAL_REUSE":{"is_en":"0"},"CSI":{"is_en":"0"},"EDCCA":{"is_en":"1"}}"#,
    ]
    .concat()
}
