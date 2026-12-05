use std::{collections::BTreeMap, ptr};

use serde::Serialize;
use windows::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, NO_ERROR},
    NetworkManagement::{
        IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2},
        Ndis::{
            IF_OPER_STATUS, IfOperStatusDormant, IfOperStatusDown, IfOperStatusLowerLayerDown,
            IfOperStatusNotPresent, IfOperStatusTesting, IfOperStatusUp, TUNNEL_TYPE_NONE,
        },
    },
};

use super::{IssueCode, sanitize_label};

const MAX_NET_INTERFACES: usize = 256;
const MAX_ALIAS_CHARS: usize = 64;

const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_TUNNEL: u32 = 131;

const FLAG_HARDWARE_INTERFACE: u8 = 0x01;
const FLAG_FILTER_INTERFACE: u8 = 0x02;
const FLAG_ENDPOINT_INTERFACE: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NetIfaceCounters {
    pub(super) rx_bytes: u64,
    pub(super) tx_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum NetLink {
    Up,
    Down,
    LowerLayerDown,
    Dormant,
    Testing,
    NotPresent,
    Unknown,
}

impl NetLink {
    pub(super) fn active(self) -> bool {
        matches!(self, Self::Up | Self::Unknown)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NetInterface {
    pub(super) luid: u64,
    pub(super) name: String,
    pub(super) link: NetLink,
    pub(super) included_in_total: bool,
    pub(super) counters: NetIfaceCounters,
}

pub(super) type NetworkSample = BTreeMap<u64, NetInterface>;

#[derive(Clone, Debug)]
pub(super) struct RawIfRow {
    pub(super) luid: u64,
    pub(super) if_type: u32,
    pub(super) tunnel_type: i32,
    pub(super) flags_bitfield: u8,
    pub(super) oper_status: NetLink,
    pub(super) alias: String,
    pub(super) description: String,
    pub(super) rx_bytes: u64,
    pub(super) tx_bytes: u64,
}

struct MibIfTable2Guard(*mut MIB_IF_TABLE2);

impl Drop for MibIfTable2Guard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `GetIfTable2` and is freed exactly once here.
            unsafe { FreeMibTable(self.0.cast()) };
        }
    }
}

fn map_oper_status(status: IF_OPER_STATUS) -> NetLink {
    if status == IfOperStatusUp {
        NetLink::Up
    } else if status == IfOperStatusDown {
        NetLink::Down
    } else if status == IfOperStatusLowerLayerDown {
        NetLink::LowerLayerDown
    } else if status == IfOperStatusDormant {
        NetLink::Dormant
    } else if status == IfOperStatusTesting {
        NetLink::Testing
    } else if status == IfOperStatusNotPresent {
        NetLink::NotPresent
    } else {
        NetLink::Unknown
    }
}

fn decode_fixed_utf16(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn is_excluded_noise(row: &RawIfRow) -> bool {
    if row.if_type == IF_TYPE_SOFTWARE_LOOPBACK {
        return true;
    }
    if (row.flags_bitfield & (FLAG_FILTER_INTERFACE | FLAG_ENDPOINT_INTERFACE)) != 0 {
        return true;
    }
    if row.if_type == IF_TYPE_TUNNEL && row.tunnel_type != TUNNEL_TYPE_NONE.0 {
        return true;
    }
    let alias_lower = row.alias.to_ascii_lowercase();
    let desc_lower = row.description.to_ascii_lowercase();
    desc_lower.contains("isatap")
        || desc_lower.contains("teredo")
        || desc_lower.contains("6to4")
        || desc_lower.contains("iphttps")
        || desc_lower.contains("kernel debug")
        || desc_lower.starts_with("wan miniport")
        || desc_lower.starts_with("microsoft wi-fi direct virtual adapter")
        || alias_lower.starts_with("isatap")
        || alias_lower.starts_with("teredo")
        || alias_lower.starts_with("6to4")
        || alias_lower.starts_with("local area connection* ")
}

fn is_virtual_switch(row: &RawIfRow) -> bool {
    let alias_lower = row.alias.to_ascii_lowercase();
    let desc_lower = row.description.to_ascii_lowercase();
    alias_lower.starts_with("vethernet (")
        || desc_lower.contains("hyper-v virtual ethernet")
        || desc_lower.contains("wsl")
}

pub(super) fn classify_if_rows(rows: &[RawIfRow]) -> Result<NetworkSample, IssueCode> {
    struct Candidate {
        luid: u64,
        name: String,
        link: NetLink,
        hardware: bool,
        virtual_switch: bool,
        counters: NetIfaceCounters,
    }

    let mut candidates = Vec::new();
    for row in rows {
        if candidates.len() >= MAX_NET_INTERFACES {
            break;
        }
        if is_excluded_noise(row) {
            continue;
        }
        let mut name = sanitize_label(&row.alias);
        if name.is_empty() {
            name = format!("Interface {}", row.luid & 0xFFFF);
        } else if name.chars().count() > MAX_ALIAS_CHARS {
            name = name.chars().take(MAX_ALIAS_CHARS).collect();
        }
        let hardware = (row.flags_bitfield & FLAG_HARDWARE_INTERFACE) != 0;
        let virtual_switch = is_virtual_switch(row);
        candidates.push(Candidate {
            luid: row.luid,
            name,
            link: row.oper_status,
            hardware,
            virtual_switch,
            counters: NetIfaceCounters {
                rx_bytes: row.rx_bytes,
                tx_bytes: row.tx_bytes,
            },
        });
    }

    if candidates.is_empty() {
        return Err(IssueCode::SourceMissing);
    }

    let has_active_hardware = candidates
        .iter()
        .any(|c| c.hardware && !c.virtual_switch && c.link.active());
    let has_any_hardware = candidates.iter().any(|c| c.hardware && !c.virtual_switch);

    let mut sample = BTreeMap::new();
    for c in candidates {
        let included_in_total = if has_active_hardware {
            c.hardware && !c.virtual_switch && c.link.active()
        } else if has_any_hardware {
            c.hardware && !c.virtual_switch
        } else {
            !c.virtual_switch && c.link.active()
        };
        sample.insert(
            c.luid,
            NetInterface {
                luid: c.luid,
                name: c.name,
                link: c.link,
                included_in_total,
                counters: c.counters,
            },
        );
    }

    if !sample.values().any(|iface| iface.included_in_total) {
        // Fallback: include non-virtual-switch interfaces so aggregate totals still report
        // cleanly when all adapters are currently down or virtual-only.
        for iface in sample.values_mut() {
            if !iface.name.to_ascii_lowercase().starts_with("vethernet (") {
                iface.included_in_total = true;
            }
        }
    }

    Ok(sample)
}

pub(super) fn read_network() -> Result<NetworkSample, IssueCode> {
    let mut table_ptr: *mut MIB_IF_TABLE2 = ptr::null_mut();
    // SAFETY: `GetIfTable2` allocates a `MIB_IF_TABLE2` and stores its pointer in `table_ptr`.
    let status = unsafe { GetIfTable2(&mut table_ptr) };
    if status != NO_ERROR {
        return Err(if status == ERROR_ACCESS_DENIED {
            IssueCode::PermissionDenied
        } else {
            IssueCode::ReadFailed
        });
    }
    let _guard = MibIfTable2Guard(table_ptr);
    if table_ptr.is_null() {
        return Err(IssueCode::MalformedData);
    }

    // SAFETY: `table_ptr` is non-null and valid until `_guard` drops; `Table` holds `NumEntries`
    // contiguous `MIB_IF_ROW2` elements as defined by the Windows IP Helper API.
    let rows = unsafe {
        let num_entries = (*table_ptr).NumEntries as usize;
        let capped = num_entries.min(4_096);
        let slice = std::slice::from_raw_parts((*table_ptr).Table.as_ptr(), capped);
        slice
            .iter()
            .map(|row| RawIfRow {
                luid: row.InterfaceLuid.Value,
                if_type: row.Type,
                tunnel_type: row.TunnelType.0,
                flags_bitfield: row.InterfaceAndOperStatusFlags._bitfield,
                oper_status: map_oper_status(row.OperStatus),
                alias: decode_fixed_utf16(&row.Alias),
                description: decode_fixed_utf16(&row.Description),
                rx_bytes: row.InOctets,
                tx_bytes: row.OutOctets,
            })
            .collect::<Vec<_>>()
    };

    classify_if_rows(&rows)
}
