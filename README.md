# netwatcher

A background service that works out why your Wi-Fi broke before it tries to fix it. It tells a bad access point from an internet outage, a full line or a faulty Wi-Fi card, and acts only on what it can repair.

It writes each decision to a log, which calls an access point a "radio". Here one stops working, and netwatcher moves to another one of the same network:

```text
2027-01-15 08:07:29 trouble (dead) on 'lab-main' 02:00:00:00:02:00: router answered 0 of 15, internet no; the laptop sent 0 KB/s
2027-01-15 08:07:29 radio 02:00:00:00:02:00 failed (bad-link), time 1: left alone for 10 min
2027-01-15 08:07:35 trying 02:00:00:00:01:00 ('lab-main', 2412 MHz, -58 dBm): the radio in use is bad
2027-01-15 08:07:40 now on 02:00:00:00:01:00 ('lab-main', 2412 MHz, -58 dBm): router answered 15 of 15, internet yes
```

These lines come from a [simulated run](docs/sample-log.txt). The docs say "radio" too.

It helps most on networks with several access points under one name, such as in a hotel, an office or a large house. With a single access point it can still diagnose, reconnect and reset the card.

## Status: early, read this first

netwatcher works on the author's computer and a few others, all with real Wi-Fi. The decision rules are also tested against a simulated network. That is still a small number of machines, and there is no list yet of which systems and Wi-Fi cards were covered. The [lab](lab/README.md), a set of Linux tests that use real Wi-Fi software with simulated Wi-Fi cards, has not been run yet. Try netwatcher first on a computer that you can reach without its Wi-Fi.

The [manual test checklist](docs/manual-test-checklist.md) lists the exact checks to go through on each system. Reports are welcome.

## What it does

| What it finds | What it does |
|---|---|
| The radio is bad | Moves to another radio of the same network. Leaves the bad one alone for 10 minutes, and longer each time it fails. |
| No other radio works | Reconnects. |
| Reconnecting did not help, and the card shows a fault | Turns the Wi-Fi adapter off and on. If that does not help, it does one longer reset, then none for an hour. |
| The router answers, the internet does not | Waits. The fault is beyond the router. |
| Your own upload fills the line | Waits. The radio is not to blame. |

It also looks for a better radio while the signal is weak. When you join a new network, it speed-tests the strongest radios and keeps the fastest. If you pick another network or switch the Wi-Fi off, it leaves your choice alone.

[How it decides](docs/how-it-decides.md) has the exact rules and explains every log sentence.

## What works on your system

Every system gets watching, diagnosing, reconnecting and card resets. Choosing a radio, which includes the speed check, depends on the Wi-Fi software. `netwatcher status` tells you what applies to your computer.

| System | Chooses a radio |
|---|---|
| Linux, wpa_supplicant (also under NetworkManager) | yes, if netwatcher can reach wpa_supplicant and it accepts a chosen radio |
| Linux, iwd (also under NetworkManager) | no, except in iwd's developer mode |
| Linux, ConnMan | no, ConnMan manages the radios itself |
| macOS 13 or later | no, macOS hides network names from services |
| Windows 10 and 11 | yes, unless Windows blocks access to Wi-Fi details |

Windows 11 24H2 may block those details without location access. Only IPv4 is checked, so do not use netwatcher on an IPv6-only network. [Platforms](docs/platforms.md) has the details.

## Try it without changing anything

There are no ready-made downloads yet. Build it with [Rust](https://www.rust-lang.org/tools/install) 1.89 or later:

```sh
git clone https://github.com/perfekt1406-hub/netwatcher
cd netwatcher
cargo build --release
```

Then test your connection once. This needs no root and changes nothing. On Windows, the program is `.\target\release\netwatcher.exe`.

```sh
./target/release/netwatcher diagnose
```

```text
wlan0: connected to 'lab-main', radio 02:00:00:00:01:00, -76 dBm
router answered 15 of 15, internet yes
Verdict 0: the link works
```

To see which features work on your computer, and why any are off, run `sudo ./target/release/netwatcher status`. It changes nothing either. On Linux, without root it often cannot reach wpa_supplicant and shows features as off that work in the service.

To watch it work before you install it, use `sudo ./target/release/netwatcher run` and stop it with Ctrl+C. This is the real watcher, so it can move, reconnect and reset your Wi-Fi. It logs to the [log file](#files), not to the terminal.

## Install

Read [what it sends over the network](#what-it-sends-over-the-network) first, because the speed check uses data. The speed check needs `curl`, which comes with macOS and current Windows versions. Without it, everything else still works.

On Linux and macOS:

```sh
sudo ./target/release/netwatcher install
```

On Windows, in a terminal opened as administrator:

```powershell
.\target\release\netwatcher.exe install
```

This copies the program, sets up a service that starts at boot, and starts it. On Linux it supports systemd, OpenRC and runit. Afterwards, `status` should say `Watcher: running`. To upgrade, run `install` again from the new version.

On Linux you can then use the `netwatcher` command from anywhere. On macOS and Windows the installed copy is not on your `PATH`. Use the program you built, or the full path given in [platforms](docs/platforms.md).

### Uninstall

```sh
sudo ./target/release/netwatcher uninstall --purge
```

`--purge` also deletes the log and saved state. Leave it out to keep them. The settings file always stays. Run this from the program you built: `uninstall` also removes the installed copy, and on Windows the installed copy cannot delete itself.

If you installed with `--config PATH`, give the same option here. Otherwise `--purge` looks for the files in the default places.

## What it sends over the network

- **A ping to 1.1.1.1 about every 2 seconds.** If the network blocks ping, it opens a TCP connection to port 443 there instead. Change the address with `WIFI_GUARD_PING`.
- **Pings to your router** when it checks the connection.
- **A speed test against speed.cloudflare.com** when you join a new network with two or more usable radios. It downloads up to 5 MB and uploads 64 KB for each radio. With the default of 3 radios, that is about 15 MB. Going back and forth between two networks starts a new test each time.
- **A small request to speed.cloudflare.com**, at most every 30 seconds, while ping has not been answered yet on a connection.

It does not notice metered connections. To turn the speed test off, create the [settings file](#files) with the line `WIFI_GUARD_SPEEDN=0` before you install. The number is how many radios to test.

The log and saved state stay on your computer. They contain network names and radio addresses, which can show where you have been. Remove those before you share a log.

## Files

| | Settings | Log | Saved state |
|---|---|---|---|
| Linux | `/etc/netwatcher.conf` | `/var/log/netwatcher.log` | `/var/lib/netwatcher/` |
| macOS | `/etc/netwatcher.conf` | `/Library/Logs/netwatcher.log` | `/Library/Application Support/netwatcher/` |
| Windows | `%ProgramData%\netwatcher\netwatcher.conf` | `%ProgramData%\netwatcher\netwatcher.log` | `%ProgramData%\netwatcher\` |

On Linux and macOS, only root can read the log and saved state. The settings file is optional and holds `NAME=value` lines. Restart the `netwatcher` service after a change (with systemd: `sudo systemctl restart netwatcher`). [Configuration](docs/configuration.md) lists every setting and its default.

## Use in scripts

`netwatcher diagnose` tests the router and the internet once, and reports the result as an exit code. It does not look for a full line or a card fault, which only the running service does.

| Code | Meaning |
|---|---|
| 0 | The link works. |
| 1 | The radio is bad. |
| 2 | The router answers, the internet does not. |
| 3 | There is no connected Wi-Fi. |
| 64 | Wrong usage. |
| 78 | Bad settings. |

The other commands use 0 for success, 1 for failure, and the same 64 and 78. `netwatcher help` lists all commands.

## License

[MIT](LICENSE)
