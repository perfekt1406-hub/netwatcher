//! The Wi-Fi interface as the kernel shows it, for the one question the stacks cannot answer
//! themselves: does the interface still exist, or is only the daemon silent?

use std::path::Path;

use crate::types::LinkState;

/// One network interface by name.
#[derive(Clone, Debug)]
pub struct Iface {
    name: String,
}

impl Iface {
    /// The interface named `name` (it need not exist).
    pub fn new(name: &str) -> Iface {
        Iface { name: name.to_string() }
    }

    /// Its name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The link state to report when the stack knows nothing about the interface:
    /// `NoInterface` when the kernel has none of that name, else `Disconnected`.
    pub fn missing_state(&self) -> LinkState {
        if Path::new("/sys/class/net").join(&self.name).exists() {
            return LinkState::Disconnected;
        }
        LinkState::NoInterface
    }
}
