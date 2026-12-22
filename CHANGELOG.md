# Changelog

## Unreleased (0.1.0)

First public version. Nothing has been released yet.

### Added

- Watching the Wi-Fi, and working out whether the radio, the network or the card is at fault.
- Moving to a better radio, a record of failed radios, and a speed check of new networks, where the system allows it.
- Reconnecting, and resetting the card when it shows a fault.
- Name groups, for one local network with several names.
- Linux (wpa_supplicant, NetworkManager, iwd, ConnMan), macOS and Windows.
- Installing as a service with systemd, OpenRC, runit, launchd or the Windows service manager.
- Simulation tests of the decision rules.

### Known limits

- Used on a few real computers so far, with no record yet of which systems they cover. The Linux lab has not been run.
- macOS hides network names from services, so only watching, diagnosing, reconnecting and resetting work there.
- Normal iwd and ConnMan cannot be told which radio to use.
- Windows 11 24H2 may block Wi-Fi details without location access.
- Only IPv4 is checked.
