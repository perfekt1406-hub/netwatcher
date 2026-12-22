# netwatcher

netwatcher is a background service that watches your Wi-Fi and repairs it. When the connection breaks, it works out what is at fault: the access point, the network behind it, or your Wi-Fi card. Then it acts on that. It can:

- move to another access point of the same network when the one in use stops working or is weak;
- leave a failed access point alone for a while, longer each time it fails;
- compare the strongest access points of a newly joined network and keep the fastest;
- reconnect, and reset the Wi-Fi card when the card itself shows a fault;
- write each decision to a log, one plain sentence per line.

It does nothing when the fault is not yours to fix, such as an internet outage behind a working router. In these docs an access point is called a "radio".

## Status: early, read this first

- The decision rules are tested in simulation. The tests use a fake network and need no Wi-Fi card, so the same tests run on Linux, macOS and Windows.
- **The macOS and Windows support has not been run on real hardware yet.**
- **The Linux lab, which tests against real Wi-Fi software with simulated radios, has not been run yet.**
- What works depends on your system:

| System | Watch, diagnose, reconnect, reset the card | Choose a better radio, speed check |
|---|---|---|
| Linux, wpa_supplicant | yes | yes, if wpa_supplicant can be told to change radio |
| Linux, NetworkManager with wpa_supplicant | yes | yes, if netwatcher can reach wpa_supplicant |
| Linux, iwd (also under NetworkManager) | yes | no: normal iwd cannot be told which radio to use |
| Linux, ConnMan | yes | no: ConnMan manages the radios itself |
| macOS 13 or later | yes | no: macOS hides network names from services |
| Windows 10 and 11 | yes | yes, if Windows gives access to Wi-Fi details |

Windows 11 24H2 may block Wi-Fi details without location access. netwatcher then works as it does on macOS. See [platforms](docs/platforms.md) for the full table.

## Install

You need root or administrator rights. You also need `curl` for the speed check. macOS and current Windows versions include it. There are no ready-made downloads yet, so build it with [Rust](https://www.rust-lang.org/tools/install) 1.89 or later:

```sh
git clone https://github.com/perfekt1406-hub/netwatcher
cd netwatcher
cargo build --release
```

**Before you install**, read [what it sends over the network](#what-it-sends-over-the-network). The speed check uses data when you join a new network.

Linux and macOS:

```sh
sudo ./target/release/netwatcher install
```

Windows, in a terminal opened as administrator:

```powershell
.\target\release\netwatcher.exe install
```

`install` sets up a service that starts at boot, and starts it. It supports systemd, OpenRC and runit on Linux, launchd on macOS, and the Windows service manager. Where the program ends up:

- **Linux:** it is copied to `/usr/local/bin/netwatcher`.
- **macOS:** it is copied to `/Library/Application Support/netwatcher/netwatcher`. Only root can open that folder, so the `netwatcher` command is not found by name. Use the full path with `sudo`, or the copy you built.
- **Windows:** it is copied to `%ProgramFiles%\netwatcher\netwatcher.exe`. It is a single file and needs no other download.

To upgrade, run `install` again from the new version. On Linux and macOS, `install` stops with a message if users other than root can change one of the folders it needs.

To try it without installing, run `sudo ./target/release/netwatcher run`. Stop it with Ctrl+C. This is the real watcher: it can move, reconnect and reset your Wi-Fi.

## Commands

| Command | What it does |
|---|---|
| `netwatcher run` | Runs the watcher in this terminal. |
| `netwatcher install` | Installs and starts the service. |
| `netwatcher uninstall` | Stops and removes the service, and the copy of the program that `install` made. Keeps the settings, the log and the saved state. |
| `netwatcher uninstall --purge` | Also deletes the log and saved state. Keeps the settings file. |
| `netwatcher status` | Shows the Wi-Fi software found, what works on this machine, the settings and the failed radios. |
| `netwatcher diagnose` | Tests the router and the internet once and prints the result. |
| `netwatcher diagnose --speed` | Also runs the speed test. |
| `netwatcher version` | Prints the version. |
| `netwatcher help` | Prints the help. |

`run`, `install` and `uninstall` need root or administrator rights. `status` and `diagnose` change nothing and also work without them, but then they may see less. On Linux, use `sudo netwatcher status`: without root it often cannot reach wpa_supplicant, for example under NetworkManager, and then shows features as off that work in the service.

Add `--config PATH` to use another settings file. The Windows service cannot use one: there `install` refuses the option. If you installed with `--config PATH`, give the same option to `uninstall --purge`. Otherwise it looks for the log and saved state in the default places.

To remove everything, run `uninstall --purge` in one go. A plain `uninstall` also removes the installed program, so you would need another copy to purge later. On Windows, run it from another copy of the program: the installed one cannot delete itself, and then tells you which file to delete.

`--purge` reads the settings to find the files. If the settings are bad, or users other than root can change them, it removes nothing and exits with 78. If a watcher is still running after 20 seconds, it leaves the log and saved state in place and exits with 1.

Exit codes: 0 success, 1 failure, 64 wrong usage, 78 bad settings. `diagnose` uses 0 when the link works, 1 when the radio is bad, 2 when the router answers but the internet does not, and 3 when there is no connected Wi-Fi.

## Files

| | Settings | Log | Saved state |
|---|---|---|---|
| Linux | `/etc/netwatcher.conf` | `/var/log/netwatcher.log` | `/var/lib/netwatcher/` |
| macOS | `/etc/netwatcher.conf` | `/Library/Logs/netwatcher.log` | `/Library/Application Support/netwatcher/` |
| Windows | `%ProgramData%\netwatcher\netwatcher.conf` | `%ProgramData%\netwatcher\netwatcher.log` | `%ProgramData%\netwatcher\` |

On macOS, start-up errors go to `/Library/Logs/netwatcher.err.log`. Only root can read the log and the saved state on Linux and macOS.

The settings file is optional. It holds `NAME=value` lines. See [configuration](docs/configuration.md) for every setting.

## What it sends over the network

- **A ping to 1.1.1.1 about every 2 seconds.** Change the address with `WIFI_GUARD_PING`. If a network blocks ping, it opens a TCP connection to port 443 there instead.
- **Pings to your router** when something looks wrong.
- **A speed test against speed.cloudflare.com** when you join a new network that has two or more usable radios. It runs `curl` and downloads up to 5 MB (for at most 4 seconds) and uploads 64 KB (for at most 10 seconds) **for each radio tested**. With the default of 3 radios that is up to about 15 MB. If you go back and forth between two networks, each change starts a new test. If ping has not been answered yet, it also sends that host a small request, at most every 30 seconds, to see whether the internet works.
- **One such test** each time you run `netwatcher diagnose --speed`.

It does not look for metered connections. To turn the speed check off, put this in the settings file before you install, or restart the service afterwards:

```sh
WIFI_GUARD_SPEEDN=0
```

The log and saved state stay on your computer. They contain network names and radio addresses, which can show where you have been. Remove those before you share a log.

## What the log looks like

```text
2027-01-15 08:07:29 trouble (dead) on 'lab-main' 02:00:00:00:02:00: router answered 0 of 15, internet no; the laptop sent 0 KB/s
2027-01-15 08:07:29 radio 02:00:00:00:02:00 failed (bad-link), time 1: left alone for 10 min
2027-01-15 08:07:35 trying 02:00:00:00:01:00 ('lab-main', 2412 MHz, -58 dBm): the radio in use is bad
2027-01-15 08:07:40 now on 02:00:00:00:01:00 ('lab-main', 2412 MHz, -58 dBm): router answered 15 of 15, internet yes
```

This comes from a simulation. The [full sample](docs/sample-log.txt) covers about 75 simulated minutes.

## More

- [How it decides](docs/how-it-decides.md): the rules, the numbers and the log sentences.
- [Configuration](docs/configuration.md): every setting and its default.
- [Platforms](docs/platforms.md): what works where, and why.
- [Manual test checklist](docs/manual-test-checklist.md): what still needs testing on real hardware. Reports are welcome.
- [Changelog](CHANGELOG.md)

## License

[MIT](LICENSE)
