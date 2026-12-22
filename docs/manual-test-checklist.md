# Manual test checklist

These checks need real hardware or real Wi-Fi software. netwatcher has been used on a mix of real computers and worked, but **these checks have not been ticked off one by one yet**. An empty box means that no result is recorded. The simulation tests cover the decision rules, but not how each operating system behaves.

Test on a machine you can reach without its Wi-Fi. Some checks cut the connection.

When you report a result, include the OS version, the Wi-Fi card, the output of `netwatcher status` (with `sudo` on Linux and macOS), and the log lines. Replace network names and radio addresses first.

## Do these first

A mistake here could leave a computer without Wi-Fi, or act against its user.

- [ ] **A disabled adapter stays off.** Windows: disable the Wi-Fi adapter in Windows and wait 10 minutes. Linux and macOS: switch the Wi-Fi off. The watcher never switches it on, also after a restart of the service.
- [ ] **Reset and reconnect.** Cause a card reset. The adapter goes off and on, the computer rejoins its network, and the address and default route are back. Do the same for `nothing else works: reconnecting`.
- [ ] **Kill in the middle of a reset, then restart.** Kill the watcher while the adapter is off (`kill -9`, or end the task on Windows), then start it. The adapter is on again and the log says `finishing an interrupted reset`. A normal stop waits for the reset to finish.
- [ ] **Install, upgrade, uninstall.** `install` works and the watcher runs again after a reboot. `install` from a newer build replaces the program and restarts the service. `uninstall` removes the service and the installed program. The adapter is on and no radio is kept off, except those you listed yourself. `uninstall --purge` also removes the log and saved state, and keeps the settings file.
- [ ] **Windows 11 24H2 without location access.** The log names the features that are off. The watcher still notices trouble and can reconnect.

## Every system

- [ ] `netwatcher status` names the right interface and Wi-Fi software.
- [ ] `netwatcher diagnose` on a working network prints `router answered 15 of 15, internet yes`, or says the router ignores pings.
- [ ] A second `run` is refused while the service runs.
- [ ] A bad value, such as `WIFI_GUARD_FLOOR=abc`, stops the start with a message that names the setting.
- [ ] Unplug the router's internet cable. The log says `not this radio's fault` and the computer stays on its radio.
- [ ] Switch the Wi-Fi off for 5 minutes. The log has one line about it, and the watcher does not switch it on.
- [ ] Sleep for 10 minutes and wake. The log says the connection counts as new, and no radio is blamed.
- [ ] Choose another network, or disconnect, while the log shows `trying`. The watcher leaves your choice alone.
- [ ] A command in a folder that other users can change is refused, with exit code 78 (not on Windows).
- [ ] Connect a VPN that blocks other traffic. No radio is blamed.
- [ ] With Ethernet also connected, turn off the access point. The trouble is still noticed.
- [ ] After `install --config PATH` (not on Windows), `uninstall --purge --config PATH` removes the files named in that settings file.

## Where radios can be chosen

Use a network with two access points of one name.

- [ ] Joining it starts one speed check, and the pick is logged.
- [ ] With `WIFI_GUARD_SPEEDN=0`, nothing contacts speed.cloudflare.com.
- [ ] Turn off the access point in use. The computer ends up on the other one.
- [ ] Join a network with a login page. The speed check waits until you have logged in.

## Linux

- [ ] Run the lab with each kind of Wi-Fi software: wpa_supplicant, NetworkManager and iwd.
- [ ] Repeat the checks above on a real card with wpa_supplicant alone, NetworkManager and iwd.
- [ ] ConnMan: the link is watched, and the log says that ConnMan manages the radios.
- [ ] Radios in your own `bssid_ignore` list stay there after the watcher stops.
- [ ] NetworkManager without `nmcli`: the log says to set `WIFI_GUARD_BACKEND`.
- [ ] Under NetworkManager, `sudo netwatcher status` shows the same features as the service's log.
- [ ] Check NetworkManager on Fedora or openSUSE, where wpa_supplicant has no control socket.
- [ ] Install under systemd, OpenRC and runit.
- [ ] After an adapter reset, the address and default route are back.
- [ ] `WIFI_GUARD_RESET=driver`, levels 1 and 2, on a PCI card and a USB card.
- [ ] Normal iwd: the log names radio choice as off, and no `trying` line appears.

## macOS

Test on Intel and Apple silicon if you can.

- [ ] The log says that features are off because names are hidden.
- [ ] Does macOS rejoin by itself after the watcher disconnects? How long does it take?
- [ ] The reset turns Wi-Fi off and on, and macOS rejoins.
- [ ] A scan still gives a count of radios.
- [ ] Pings and TCP checks leave through the Wi-Fi when Ethernet is connected.

## Windows

Test on Windows 10, and on Windows 11 24H2 or later.

- [ ] On 24H2, does the service see network names with location access on?
- [ ] Turn location access on again. The features return within 10 minutes.
- [ ] How long is the connection gone during a move to another radio? Does Windows move away again?
- [ ] The service stops within a few seconds when no card reset is running.
- [ ] The `.exe` starts on a fresh Windows without any other download.
- [ ] `install --config PATH` is refused with a clear message.
- [ ] An adapter with a renamed or non-English name can be reset.
