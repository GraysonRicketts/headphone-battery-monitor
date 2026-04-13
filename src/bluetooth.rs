use std::collections::HashMap;

use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationKind};
use windows::Foundation::Collections::IIterable;
use windows::Foundation::IPropertyValue;
use windows::core::{HSTRING, Interface};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::models::BtDevice;

// Classic BT and BLE protocol IDs
const AQS_FILTER: &str = concat!(
    r#"System.Devices.Aep.ProtocolId:="{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}""#,
    " OR ",
    r#"System.Devices.Aep.ProtocolId:="{BB7BB05E-5972-42B5-94FC-76EAA7084D49}""#,
);

const PROP_IS_CONNECTED: &str = "System.Devices.Aep.IsConnected";

// Windows stores battery here for both Classic BT (from HFP AT+CIND) and BLE devices
// (from GATT Battery Service, read internally by the OS).
const PROP_BT_BATTERY: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";

struct AepEntry {
    id: String,
    name: String,
    is_connected: bool,
    mac: Option<u64>,
}

fn init_winrt() {
    unsafe { let _ = RoInitialize(RO_INIT_MULTITHREADED); }
}

pub fn scan() -> Vec<BtDevice> {
    // Run AEP and Device-kind enumerations concurrently — each can take 10-20 s,
    // so parallel cuts the total wall time roughly in half.
    let (tx_aep, rx_aep) = std::sync::mpsc::channel::<Vec<AepEntry>>();
    let (tx_bat, rx_bat) = std::sync::mpsc::channel::<HashMap<u64, u8>>();

    std::thread::spawn(move || {
        init_winrt();
        let _ = tx_aep.send(enumerate_aeps());
    });
    std::thread::spawn(move || {
        init_winrt();
        let _ = tx_bat.send(enumerate_device_batteries());
    });

    let aeps = rx_aep.recv().unwrap_or_default();
    let batteries = rx_bat.recv().unwrap_or_default();

    aeps.into_iter()
        .filter(|d| d.is_connected)
        .map(|dev| {
            let battery = dev.mac.and_then(|mac| batteries.get(&mac).copied());
            BtDevice { id: dev.id, name: dev.name, battery }
        })
        .collect()
}

/// Enumerate Bluetooth Association Endpoint devices to find connected ones.
fn enumerate_aeps() -> Vec<AepEntry> {
    let extra_props = vec![HSTRING::from(PROP_IS_CONNECTED)];
    let iterable = match IIterable::<HSTRING>::try_from(extra_props) {
        Ok(i) => i,
        Err(_) => return vec![],
    };
    let op = match DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
        &HSTRING::from(AQS_FILTER),
        &iterable,
        DeviceInformationKind::AssociationEndpoint,
    ) {
        Ok(op) => op,
        Err(_) => return vec![],
    };
    let collection = match op.get() {
        Ok(c) => c,
        Err(_) => return vec![],
    };

    let count = collection.Size().unwrap_or(0);
    let mut result = Vec::new();
    for i in 0..count {
        let dev = match collection.GetAt(i) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let props = match dev.Properties() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let name = dev.Name().map(|s: HSTRING| s.to_string())
            .unwrap_or_else(|_| "Unknown Device".to_string());
        let id = dev.Id().map(|s: HSTRING| s.to_string()).unwrap_or_default();
        let is_connected = props
            .Lookup(&HSTRING::from(PROP_IS_CONNECTED)).ok()
            .and_then(|v: windows::core::IInspectable| v.cast::<IPropertyValue>().ok())
            .and_then(|v| v.GetBoolean().ok())
            .unwrap_or(false);
        let mac = parse_bt_mac_from_aep_id(&id);
        result.push(AepEntry { id, name, is_connected, mac });
    }
    result
}

/// Build a MAC → battery% map from all PnP Device nodes.
///
/// Windows populates PROP_BT_BATTERY on:
///   - `BTHLE\Dev_<MAC>` nodes      — BLE devices (Windows reads GATT 0x180F internally)
///   - `BTHENUM\{0000111e...}` nodes — Classic BT headphones (HFP AT+CIND battery)
///
/// Only ~4 of the ~300 returned nodes will have the property set; the rest are skipped.
fn enumerate_device_batteries() -> HashMap<u64, u8> {
    let mut map = HashMap::new();
    let props = vec![HSTRING::from(PROP_BT_BATTERY)];
    let iterable = match IIterable::<HSTRING>::try_from(props) {
        Ok(i) => i,
        Err(_) => return map,
    };
    let op = match DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(
        &HSTRING::new(),
        &iterable,
        DeviceInformationKind::Device,
    ) {
        Ok(op) => op,
        Err(_) => return map,
    };
    let collection = match op.get() {
        Ok(c) => c,
        Err(_) => return map,
    };

    let count = collection.Size().unwrap_or(0);
    for i in 0..count {
        let dev = match collection.GetAt(i) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let props_map = match dev.Properties() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let battery = match props_map
            .Lookup(&HSTRING::from(PROP_BT_BATTERY)).ok()
            .and_then(|v: windows::core::IInspectable| v.cast::<IPropertyValue>().ok())
            .and_then(|v| v.GetUInt8().ok())
        {
            Some(b) => b,
            None => continue,
        };
        let id = dev.Id().map(|s: HSTRING| s.to_string()).unwrap_or_default();
        if let Some(mac) = mac_from_device_node_id(&id) {
            map.insert(mac, battery);
        }
    }
    map
}

/// Extract BT MAC as u64 from an AEP device ID.
/// Format: "Bluetooth#Bluetooth<host>-<mac>" or "BluetoothLE#BluetoothLE<host>-<mac>"
fn parse_bt_mac_from_aep_id(id: &str) -> Option<u64> {
    let mac_str = id.rsplit_once('-').map(|(_, mac)| mac)?;
    let bytes: Vec<u8> = mac_str
        .split(':')
        .map(|s| u8::from_str_radix(s, 16).ok())
        .collect::<Option<Vec<_>>>()?;
    if bytes.len() != 6 { return None; }
    Some(bytes.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64))
}

/// Extract BT MAC as u64 from a Device-kind node ID.
///
/// Patterns handled:
///   `BTHLE\Dev_AABBCCDDEEFF\...`             → 0xAABBCCDDEEFF
///   `BTHENUM\...\...&AABBCCDDEEFF_C00000000` → 0xAABBCCDDEEFF
fn mac_from_device_node_id(id: &str) -> Option<u64> {
    // BTHLE pattern: "\Dev_XXXXXXXXXXXX" (12 hex chars right after the prefix)
    let id_lc = id.to_lowercase();
    if let Some(pos) = id_lc.find("\\dev_") {
        let after = &id[pos + 5..];
        let hex: String = after.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() == 12 {
            return u64::from_str_radix(&hex, 16).ok();
        }
    }
    // BTHENUM pattern: 12 hex chars immediately before "_C" (the instance suffix)
    if let Some(pos) = id.rfind("_C") {
        if pos >= 12 {
            let candidate = &id[pos - 12..pos];
            if candidate.chars().all(|c| c.is_ascii_hexdigit()) {
                return u64::from_str_radix(candidate, 16).ok();
            }
        }
    }
    None
}
