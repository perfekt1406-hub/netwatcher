# Configuration

netwatcher works without a settings file. To change something, write `NAME=value` lines in the settings file and restart the service.

```sh
# /etc/netwatcher.conf
WIFI_GUARD_SPEEDN=0        # no speed check
WIFI_GUARD_HYST=12
WIFI_HOME_NAMES="lab-main|lab other name"
```

- The file is `/etc/netwatcher.conf` on Linux and macOS, and `%ProgramData%\netwatcher\netwatcher.conf` on Windows.
- To use another file, pass `--config PATH` or set `WIFI_GUARD_CONF` in the environment. A file you name this way must exist.
- The Windows service always reads the default file. `install --config` is refused there.
- An environment variable with the same name wins over the file. The installed service does not see the variables of your terminal, so put its settings in the file.
- Use quotes around values with spaces. `#` starts a comment, after a space.
- Unknown names are ignored, so check your spelling. `netwatcher status` shows each value and where it came from.
- A bad value stops the watcher from starting. The message names the setting, and the exit code is 78. The service then stays stopped under systemd, runit and Windows. OpenRC gives up after a few quick tries, and launchd tries again every 30 seconds. On Windows the message is in the default log, after `not started:`. On macOS it is in `/Library/Logs/netwatcher.err.log`.
- On Linux and macOS the watcher runs as root, so it checks what it relies on: the settings file, the commands in the settings, script files in their arguments, and the folders of `WIFI_GUARD_DB` and `WIFI_GUARD_STATE`. All of these, and every folder above them, must belong to root, and other users must not be able to change them. Otherwise it does not start, and the exit code is 78. So a script in your home folder is refused. `/usr/local/sbin` or `/etc` are good places.

Commands are run directly, not through a shell, so pipes and variables do not work. Quotes group words. A backslash escapes a space, a quote or another backslash. Elsewhere it stays as it is, so Windows paths work.

On Linux and macOS, give a command with its full path, such as `/usr/local/sbin/reset-wifi`. A relative path is refused. A bare program name is looked up only in `/usr/sbin`, `/usr/bin`, `/sbin` and `/bin`, and in `/usr/local/sbin` and `/usr/local/bin` if only root can change those. Commands get almost no environment variables. When the watcher stops, a command that still runs is ended after 10 seconds.

The rules behind the numbers are in [how it decides](how-it-decides.md).

## Basics

| Setting | Default | Meaning |
|---|---|---|
| `WIFI_IF` | detected | The Wi-Fi interface to watch. On Windows, its name (such as `Wi-Fi`) or description. |
| `WIFI_GUARD_BACKEND` | `auto` | The Wi-Fi software to use on Linux: `auto`, `wpa`, `nm` or `iwd`. ConnMan is only found with `auto`. Set it to `wpa` or `iwd` if NetworkManager runs but `nmcli` is not installed. |
| `WIFI_GUARD_PING` | `1.1.1.1` | The address that stands for "the internet". IPv4 only. |
| `WIFI_GUARD_TCPPORT` | `443` | The TCP port tried on that address when ping gets no answer. |
| `WIFI_GUARD_NOTUP` | `90` | Seconds without a connection before it reconnects. |
| `WIFI_GUARD_BUSY` | `6144` | Bytes per second sent that count as a full line. |

## Choosing a radio

| Setting | Default | Meaning |
|---|---|---|
| `WIFI_GUARD_BONUS5` | `10` | How many dB more a 5 GHz radio counts. |
| `WIFI_GUARD_FLOOR` | `-84` | Radios weaker than this are ignored, in dBm. |
| `WIFI_GUARD_HYST` | `8` | How many dB better a radio must be to move to it. |
| `WIFI_GUARD_GOOD` | `-65` | At this signal or better there are no regular looks, in dBm. |
| `WIFI_GUARD_LOOK` | `600` | Seconds between looks while the signal is weak. |
| `WIFI_GUARD_LOOK1` | `3600` | The same, on a network with one radio. |
| `WIFI_GUARD_SCANWAIT` | `6` | Seconds to wait for a scan. |
| `WIFI_GUARD_CLEAN` | `300` | Answered pings in a row that erase a radio's failures. 300 is about 10 minutes. |

## Speed check

| Setting | Default | Meaning |
|---|---|---|
| `WIFI_GUARD_SPEEDN` | `3` | How many radios to test on a new network. Below 2 turns the speed check off. |
| `WIFI_GUARD_SPEEDTEST` | built in | Your own speed test command. It must print download and upload in bytes per second, as `DOWN UP`, within 60 seconds. |

## Card reset

| Setting | Default | Meaning |
|---|---|---|
| `WIFI_GUARD_RESET` | `adapter` | `adapter` turns the adapter off and on. `driver` rebinds the driver (Linux). `off` never resets. |
| `WIFI_GUARD_DRVRESET` | none | Your own reset command. It gets the level, 1 or 2, as its last argument. It replaces the built-in reset, even with `off`. It may take 120 seconds. |
| `WIFI_GUARD_AFTERRESET` | none | A command to run after a reset, for example to restart DHCP. Only used with `WIFI_GUARD_RESET=driver`. |
| `WIFI_GUARD_DRVPAT` | from the driver | The pattern (a regular expression) for card errors in the kernel log. Linux only. |
| `WIFI_GUARD_DRVGAP` | `600` | A second reset within this many seconds goes to level 2. |
| `WIFI_GUARD_DRVPAUSE` | `3600` | Seconds with no resets after level 2. |

## Name groups

| Setting | Default | Meaning |
|---|---|---|
| `WIFI_HOME_NAMES` | none (off) | Two or more names of one local network, separated by `\|`. |
| `WIFI_HOME_CHECK` | `30` | Seconds between checks. |
| `WIFI_HOME_DOWN` | `60` | Seconds without internet before it switches names. |
| `WIFI_HOME_EVERY` | `600` | Seconds between looks for a stronger name. |
| `WIFI_HOME_HYST` | `12` | How many dB stronger another name must be. |
| `WIFI_HOME_OFF` | `2400` | Seconds a name that gave no internet is left alone. |
| `WIFI_HOME_SWITCH` | built in | Your own command to switch names. It gets the new name and the old name as its last two arguments. |

## Files

| Setting | Default | Meaning |
|---|---|---|
| `WIFI_GUARD_LOG` | see below | The log file, or `-` to print to the terminal. |
| `WIFI_GUARD_LOGMAX` | `1048576` | Log size in bytes at which it starts a new file. The old one is kept with `.1` added to its name. 0 means no limit. |
| `WIFI_GUARD_DB` | see below | The record of failed radios. |
| `WIFI_GUARD_STATE` | see below | Other saved state: the last card reset and the speed check's pick. |
| `WIFI_GUARD_PID` | see below | The process id file. |

Under systemd the service cannot write below `/home`, and it has its own `/tmp`. Do not put these files there.

Default places:

| | Linux | macOS | Windows |
|---|---|---|---|
| Log | `/var/log/netwatcher.log` | `/Library/Logs/netwatcher.log` | `%ProgramData%\netwatcher\netwatcher.log` |
| Failed radios | `/var/lib/netwatcher/radios` | `/Library/Application Support/netwatcher/radios` | `%ProgramData%\netwatcher\radios` |
| State | `/var/lib/netwatcher/state` | `/Library/Application Support/netwatcher/state` | `%ProgramData%\netwatcher\state` |
| Process id | `/run/netwatcher.pid` | `/var/run/netwatcher.pid` | `%ProgramData%\netwatcher\netwatcher.pid` |
