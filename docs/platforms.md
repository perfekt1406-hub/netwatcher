# Platforms

netwatcher asks the system's Wi-Fi software what it can do, and skips the steps that are not possible. It logs one line at start that names what is off and why, and another line if that changes. `netwatcher status` shows the same. On Linux, run it with `sudo`. Without root it often cannot reach wpa_supplicant and shows more features as off than the service has. This is common under NetworkManager.

**Testing so far:** netwatcher works on a few real computers, but there is no record yet of which systems on this page they cover. The Linux lab has not been run yet. This page describes what the code is written to do. The [checklist](manual-test-checklist.md) lists what to check on each system.

## What works where

| Wi-Fi software | List radios | Move to a chosen radio | Keep-off list | See the radio in use |
|---|---|---|---|---|
| Linux: wpa_supplicant alone | yes | yes (see below) | yes | yes |
| Linux: NetworkManager with wpa_supplicant | yes | yes (see below) | yes | yes |
| Linux: NetworkManager, wpa_supplicant not reachable | yes | no | no | yes |
| Linux: iwd, normal mode (also under NetworkManager) | no | no | no | yes |
| Linux: iwd, developer mode | yes | yes | no | yes |
| Linux: ConnMan | no | no | no | no |
| macOS, as a service | no | no | no | no |
| Windows, Wi-Fi details allowed | yes | yes | no | yes |
| Windows, Wi-Fi details blocked | no | no | no | no |

What each missing ability turns off:

| Missing | Effect |
|---|---|
| List radios, or move to a chosen radio | No choosing of a better radio and no speed check. |
| List radios | Name groups do not compare signals. They still switch when the internet is gone. |
| Keep-off list | The system may rejoin a failed radio by itself. |
| See the radio in use | No choosing, no speed check, no record of failed radios and no name groups. |

Watching, diagnosing, reconnecting and resetting the card are there with all of them. Windows with the details blocked has limits, described below.

## Linux

You need one of wpa_supplicant, NetworkManager, iwd or ConnMan. It is detected at start, in this order: NetworkManager, iwd, ConnMan, wpa_supplicant. Set `WIFI_GUARD_BACKEND` to `wpa`, `nm` or `iwd` to force one. The service can be installed under systemd, OpenRC or runit. The program is copied to `/usr/local/bin/netwatcher`.

**wpa_supplicant.** netwatcher uses its control socket, or D-Bus if there is no socket. Some versions have no `Roam` call on D-Bus. With such a version and no control socket, it cannot move to a chosen radio.

**NetworkManager.** netwatcher needs the `nmcli` program. Without it, it waits and the log says so. In that case set `WIFI_GUARD_BACKEND` to `wpa` or `iwd`, whichever does the Wi-Fi below NetworkManager. It talks to the wpa_supplicant or iwd below NetworkManager to choose radios.

**ConnMan.** ConnMan manages the radios itself. netwatcher only looks after the health of the link.

**iwd.** In normal mode iwd does not report each radio's signal and cannot be told which radio to use. It chooses for itself. netwatcher can choose radios only when iwd runs in developer mode (`iwd -E`).

**Card reset.** The default takes the interface down and up. With `WIFI_GUARD_RESET=driver`, level 1 unbinds and rebinds the driver, and level 2 also detects the device on its bus again. That works for PCI and USB cards. Other cards are only rebound. If your DHCP client does not notice a driver reset, set `WIFI_GUARD_AFTERRESET` to a command that restarts it.

**Kernel log.** Linux is the only system where card errors in the kernel log count as a fault. `WIFI_GUARD_DRVPAT` changes the pattern.

## macOS

macOS 13 or later, Intel and Apple silicon.

`install` copies the program to `/Library/Application Support/netwatcher/netwatcher`. Only root can open that folder. To use the installed copy, write the full path:

```sh
sudo "/Library/Application Support/netwatcher/netwatcher" status
```

macOS hides network names and radio addresses from background services. They are tied to a location permission that a service cannot get. So on macOS netwatcher only looks after the health of the link: it watches, diagnoses, reconnects, and turns Wi-Fi off and on when the card shows a fault. It does not choose radios, run the speed check, record failed radios or use name groups.

macOS rejoins networks by itself. When there is no connection at all, netwatcher leaves that to macOS and only checks the card.

## Windows

Windows 10 and 11, 64-bit Intel and AMD.

**The program.** It is a single `.exe` and needs no runtime download. `install` copies it to `%ProgramFiles%\netwatcher` and the service runs that copy. `install` also limits `%ProgramData%\netwatcher` to the system and administrators.

**Location access.** Windows 11 24H2 may block Wi-Fi details for programs without location access. It is not known yet whether this also applies to a service like netwatcher. If it does, netwatcher works as it does on macOS, and the log says so. To allow access, look in Settings, Privacy & security, Location. netwatcher checks again every 10 minutes.

With the details blocked, the only card fault it can see is that the interface is gone. It can then reconnect only if the name Windows shows for the connection is also the name of a saved network that a service can use.

**Disabled adapter.** If you disable the Wi-Fi adapter, netwatcher leaves it off. It enables an adapter only if its own reset disabled it.

**Moving to a radio.** Windows takes a chosen radio only while connecting, so each move is a short disconnect. Windows may also move away again by itself. netwatcher checks which radio it ended up on.

**No connection.** Windows rejoins networks by itself and does not say whether you disconnected on purpose. netwatcher then sends no reconnect. It only checks the card.

## Everywhere

- Only IPv4 is checked. On an IPv6-only network the checks would fail, so do not use it there.
- The speed check needs `curl`. It uses the one in the system folders, and on Windows only the one that comes with Windows. Without it the log says `the speed check is off: curl was not found`, and the rest works. Your own `WIFI_GUARD_SPEEDTEST` command replaces the test, but `curl` is still used to see whether the internet works when ping gets no answer.
- It watches one Wi-Fi interface. Set `WIFI_IF` if it picks the wrong one.
