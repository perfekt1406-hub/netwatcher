//! Whether an adapter is disabled, asked from the Plug and Play manager.
//!
//! The interface table alone cannot answer this: a disabled adapter may be listed as "not
//! present", just like one that was pulled out. Taking it for gone would make the engine reset it,
//! which switches on an adapter the user switched off.

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DEVNODE_STATUS_FLAGS, CM_Get_DevNode_Status, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CM_PROB,
    CM_PROB_DISABLED, CR_SUCCESS,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{GUID, PCWSTR};

use crate::windows_util::{connection_key, wide_text, wide_z};

/// Room for a device instance id in UTF-16 units; Windows allows 200 (`MAX_DEVICE_ID_LEN`).
const ID_ROOM: usize = 256;

/// True when the adapter with this interface GUID is plugged in but disabled. False when it
/// works, is gone, or cannot be looked up.
pub(super) fn disabled(guid: &GUID) -> bool {
    device_id(guid).is_some_and(|id| problem(&id) == Some(CM_PROB_DISABLED))
}

/// The device instance id Windows stores for a network interface.
fn device_id(guid: &GUID) -> Option<Vec<u16>> {
    let (key, value) = (wide_z(&connection_key(guid.to_u128())), wide_z("PnPInstanceId"));
    let mut buffer = [0u16; ID_ROOM];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: both names are NUL-terminated, and `size` is the real size of `buffer` in bytes.
    let code = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    let id = wide_text(&buffer);
    (code.is_ok() && !id.is_empty()).then(|| wide_z(&id))
}

/// The problem code of a device (0 = none). Input: its NUL-terminated instance id. Output: `None`
/// when it is not plugged in.
fn problem(id: &[u16]) -> Option<CM_PROB> {
    let mut node = 0u32;
    // SAFETY: `id` is NUL-terminated and `node` is a live local.
    if unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
        return None;
    }
    let (mut status, mut problem) = (CM_DEVNODE_STATUS_FLAGS::default(), CM_PROB::default());
    // SAFETY: both out pointers refer to live locals; `node` was just located.
    let code = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) };
    (code == CR_SUCCESS).then_some(problem)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod an_unknown_interface {
        use super::*;

        #[test]
        fn it_is_not_called_disabled() {
            assert!(!disabled(&GUID::from_u128(1)));
        }
    }
}
