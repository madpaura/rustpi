//! Control-transfer SETUP packets.

/// Standard descriptor types (`bDescriptorType`).
pub mod desc_type {
    pub const DEVICE: u8 = 1;
    pub const CONFIGURATION: u8 = 2;
    pub const STRING: u8 = 3;
    pub const INTERFACE: u8 = 4;
    pub const ENDPOINT: u8 = 5;
    pub const HID: u8 = 0x21;
    pub const HID_REPORT: u8 = 0x22;
    pub const HUB: u8 = 0x29;
    /// The SuperSpeed hub descriptor (USB 3.2 10.15.2.1).
    pub const SS_HUB: u8 = 0x2a;
}

/// Hub port feature selectors (USB 2.0 table 11-17).
pub mod port_feature {
    pub const CONNECTION: u16 = 0;
    pub const ENABLE: u16 = 1;
    pub const SUSPEND: u16 = 2;
    pub const OVER_CURRENT: u16 = 3;
    pub const RESET: u16 = 4;
    pub const POWER: u16 = 8;
    pub const LOW_SPEED: u16 = 9;
    pub const C_CONNECTION: u16 = 16;
    pub const C_ENABLE: u16 = 17;
    pub const C_SUSPEND: u16 = 18;
    pub const C_OVER_CURRENT: u16 = 19;
    pub const C_RESET: u16 = 20;
    /// SuperSpeed hubs (USB 3.2 table 10-11): link state, warm ("BH") reset, their changes.
    pub const PORT_LINK_STATE: u16 = 5;
    pub const C_PORT_LINK_STATE: u16 = 25;
    pub const C_PORT_CONFIG_ERROR: u16 = 26;
    pub const BH_PORT_RESET: u16 = 28;
    pub const C_BH_PORT_RESET: u16 = 29;
}

// bmRequestType: direction | type | recipient.
const IN: u8 = 0x80;
const CLASS: u8 = 0x20;
const IFACE: u8 = 1;
const OTHER: u8 = 3;

// bRequest values.
const GET_STATUS: u8 = 0;
const CLEAR_FEATURE: u8 = 1;
const SET_FEATURE: u8 = 3;
const SET_HUB_DEPTH: u8 = 12;
const SET_ADDRESS: u8 = 5;
const GET_DESCRIPTOR: u8 = 6;
const SET_CONFIGURATION: u8 = 9;
const HID_SET_IDLE: u8 = 0x0a;
const HID_SET_PROTOCOL: u8 = 0x0b;

/// The 8-byte SETUP stage of a control transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    const fn new(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Setup {
        Setup {
            request_type,
            request,
            value,
            index,
            length,
        }
    }

    /// Wire format: the multi-byte fields are little-endian.
    pub fn to_bytes(&self) -> [u8; 8] {
        let v = self.value.to_le_bytes();
        let i = self.index.to_le_bytes();
        let l = self.length.to_le_bytes();
        [
            self.request_type,
            self.request,
            v[0],
            v[1],
            i[0],
            i[1],
            l[0],
            l[1],
        ]
    }

    /// Device-to-host (the data stage, if any, is IN).
    pub fn is_in(&self) -> bool {
        self.request_type & IN != 0
    }

    pub fn get_descriptor(desc_type: u8, index: u8, length: u16) -> Setup {
        let value = u16::from(desc_type) << 8 | u16::from(index);
        Setup::new(IN, GET_DESCRIPTOR, value, 0, length)
    }

    pub fn set_address(addr: u8) -> Setup {
        Setup::new(0, SET_ADDRESS, u16::from(addr), 0, 0)
    }

    pub fn set_configuration(value: u8) -> Setup {
        Setup::new(0, SET_CONFIGURATION, u16::from(value), 0, 0)
    }

    /// HID report descriptors are fetched with a *standard* request addressed to the interface.
    pub fn hid_report_descriptor(interface: u16, length: u16) -> Setup {
        let value = u16::from(desc_type::HID_REPORT) << 8;
        Setup::new(IN | IFACE, GET_DESCRIPTOR, value, interface, length)
    }

    /// `duration_4ms == 0` means "only report on change", which keeps idle devices quiet.
    pub fn hid_set_idle(interface: u16, duration_4ms: u8, report_id: u8) -> Setup {
        let value = u16::from(duration_4ms) << 8 | u16::from(report_id);
        Setup::new(CLASS | IFACE, HID_SET_IDLE, value, interface, 0)
    }

    /// `report == false` selects the boot protocol.
    pub fn hid_set_protocol(interface: u16, report: bool) -> Setup {
        Setup::new(
            CLASS | IFACE,
            HID_SET_PROTOCOL,
            u16::from(report),
            interface,
            0,
        )
    }

    pub fn hub_descriptor(length: u16) -> Setup {
        let value = u16::from(desc_type::HUB) << 8;
        Setup::new(IN | CLASS, GET_DESCRIPTOR, value, 0, length)
    }

    /// Ports are numbered from 1.
    /// The SuperSpeed hub descriptor (12 bytes).
    pub fn ss_hub_descriptor() -> Setup {
        let value = u16::from(desc_type::SS_HUB) << 8;
        Setup::new(IN | CLASS, GET_DESCRIPTOR, value, 0, 12)
    }

    /// SET_HUB_DEPTH (USB 3.2 10.16.2.9): a SuperSpeed hub's tier below the root (0 on a
    /// root port), needed for routing before its ports are used.
    pub fn set_hub_depth(depth: u16) -> Setup {
        Setup::new(CLASS, SET_HUB_DEPTH, depth, 0, 0)
    }

    pub fn hub_port_status(port: u16) -> Setup {
        Setup::new(IN | CLASS | OTHER, GET_STATUS, 0, port, 4)
    }

    pub fn hub_set_port_feature(port: u16, feature: u16) -> Setup {
        Setup::new(CLASS | OTHER, SET_FEATURE, feature, port, 0)
    }

    pub fn hub_clear_port_feature(port: u16, feature: u16) -> Setup {
        Setup::new(CLASS | OTHER, CLEAR_FEATURE, feature, port, 0)
    }
}
