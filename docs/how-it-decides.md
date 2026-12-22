# How netwatcher decides

This page describes the rules with their default numbers. Names like `WIFI_GUARD_HYST` are settings, listed in [configuration](configuration.md). Some steps need abilities that not every system has. See [platforms](platforms.md).

A "radio" is one access point. A network name can have many radios.

## Watching

About every 2 seconds it pings 1.1.1.1 through the Wi-Fi interface. Two patterns start a check:

- **Dead:** 4 pings in a row get no answer.
- **Flaky:** pings keep getting lost. Each miss adds 4 to a counter, each answer takes 1 off, and 24 starts the check.

## Who is at fault

The check sends 15 quick pings to the router, then tries the internet.

| Router | Internet | Meaning | What it does |
|---|---|---|---|
| any | answers | The link works, even if the router ignores pings. | After "dead": nothing. After "flaky": see below. |
| 14 or 15 answers | silent | The network beyond the router is down. | Blames nobody and waits about 1 minute. |
| fewer than 14 answers | silent | The radio is bad. | Blames the radio, unless the line is full. |
| no router address | not tested | The radio is bad. | Blames the radio. |

**A full line is not a bad radio.** If the computer sent 6 KB/s or more over the last 10 seconds or so, and either the internet or the router still answers, a large upload is the likely cause. It blames nobody and waits about 5 minutes.

**Flaky, but the internet answers now.** If the line was not full, the radio is blamed for the drops and it looks for another one. If there is no other, it stays and waits about 5 minutes.

### Networks that block ping, and VPNs

Before it calls the internet silent, it tries two other ways:

1. A TCP connection to port 443 of the same address through the Wi-Fi.
2. A ping by the computer's normal route, for VPNs that block everything outside the VPN. This only counts when no other physical connection, such as Ethernet, is up.

If one works, it uses that way until the network name changes or plain ping works again, and logs it once.

## Failed radios

A failed radio is left alone for 10 minutes, then 40 minutes, 2 h 40 min, 10 h 40 min, and then a day each time. About 10 clean minutes on it (300 answered pings in a row) erase its record. The record survives restarts. It is dropped a week after the radio's time is over.

Where the Wi-Fi software has a keep-off list, failed radios go on it, so the system does not rejoin them by itself. If no other radio of that name is heard, the list is emptied: a bad radio is better than no Wi-Fi. The watcher takes its radios off the list again when it stops.

Radios you put on that list yourself (`bssid_ignore` in wpa_supplicant) stay there, and the watcher does not move to them.

Where there is no keep-off list, the system may join a failed radio again. The watcher then looks for another one, at most 3 times in 30 minutes.

## Moving to a better radio

It scans and ranks the radios of the network name in use by signal:

- 5 GHz and higher bands count 10 dB more.
- Radios weaker than -84 dBm are ignored.
- A radio must be at least 8 dB better to be worth a move. If the radio in use is bad, this does not apply.

It tries up to 3 radios. Each must pass the router and internet check, or it is marked as failed. If none works and the old radio was not bad, it goes back to the old one.

It looks:

- about 10 seconds after each new connection, unless the speed check runs;
- every 10 minutes while the signal is weaker than -65 dBm, or once an hour if the network has one radio;
- when the radio in use is blamed.

**Your choice wins.** If you pick another network, switch the Wi-Fi off or disconnect during a look, a check or a repair, it stops there. It leaves your choice as it is and blames no radio.

## Speed check of a new network

A strong signal does not mean a fast connection. On a network it did not check last time, it tests the 3 strongest radios that are not being left alone. For each one it moves there, runs the check above, then runs a speed test. The best √(download × upload) wins, so upload counts as much as download.

The winner becomes the network's pick:

- If the Wi-Fi wanders off, the watcher goes back to it. It gives up after 3 returns, unless 30 minutes pass without one.
- While on the pick, it does not look for a stronger signal.
- The last network and its pick are remembered over a restart. Joining another network and coming back starts a new check.

Names of one [name group](#name-groups) count as one network here.

The check waits until the internet has answered, so a login page does not use it up. A network with fewer than two usable radios is not tested. If no radio moves any data, it goes back to ranking by signal.

The test downloads up to 5 MB in at most 4 seconds and uploads 64 KB in at most 10 seconds, for each radio. `WIFI_GUARD_SPEEDN=0` turns it off.

## Reconnecting

If the radio is bad and no other works, it reconnects and waits 12 seconds.

If the computer is not connected at all for 90 seconds, it also reconnects. It does not on iwd without NetworkManager, ConnMan, macOS and Windows. They rejoin by themselves and cannot tell the watcher whether you disconnected on purpose. There it only logs that it is not interfering.

It waits, with no reconnect or reset, while:

- the Wi-Fi is switched off, or on Windows the adapter is disabled;
- you disconnected on purpose, where the system can tell (wpa_supplicant and NetworkManager);
- no Wi-Fi interface has appeared yet.

## Resetting the card

A reset happens only after reconnecting did not help **and** the card shows a fault:

- its interface is gone;
- it logged errors in the kernel log in the last 5 minutes (Linux only);
- it refuses to scan;
- a scan hears nothing, though a look in the last 10 minutes heard 3 or more radios.

It never resets for things a reset cannot fix: a radio that refuses the computer, a silent router, an outage behind the router, or Wi-Fi software that does not answer.

By default a reset turns the adapter off and on. It stays off for 2 seconds at level 1 and 10 seconds at level 2. On Linux, `WIFI_GUARD_RESET=driver` unbinds the driver from the card and binds it again instead. `WIFI_GUARD_RESET=off` turns resets off, unless you set your own reset command.

Level 1 comes first. Level 2 is stronger, and is used if level 1 ran less than 10 minutes ago and did not bring the internet back. After level 2 there are no resets for an hour, so it cannot loop. A restart keeps this count. It does not reset a card that you switched off. A built-in reset that was cut off is finished at the next start.

## After sleep

If the machine slept or its clock jumped, the connection counts as new. Old measurements are dropped.

## Name groups

Some routers serve one local network under two or more names. List them to let the watcher switch between them. The names must already be saved on the computer.

```sh
WIFI_HOME_NAMES="lab-main|lab other name"
```

While on one of these names, it checks every 30 seconds and switches when:

- the internet has been gone for 60 seconds, the check blames the radio, and another name is available; or
- another name's best radio is at least 12 dB stronger, looked at every 10 minutes.

After a switch the internet must answer within 30 seconds. Otherwise it goes back and leaves that name alone for 40 minutes. It does not switch when the line itself is down or full, because every name shares it.

## Log sentences

Each line starts with the local date and time. Words in capitals below stand for real values. Name-group lines have `home: ` after the time.

| Sentence | Meaning |
|---|---|
| `started`, `stopped` | The watcher started or stopped. |
| `watching IFACE with STACK` | The interface and the Wi-Fi software it found. |
| `no Wi-Fi to watch yet (WHY): trying again every 10 s` | No interface or no Wi-Fi software yet. |
| `features off on this machine: LIST (REASON)` | What this system cannot do. `all features on` means nothing is missing. |
| `trouble (dead) on 'NAME' RADIO: router answered N of 15, internet no; the laptop sent N KB/s` | A check ran. This is what it measured. |
| `the router answers, the internet does not: not this radio's fault` | An outage behind the router. |
| `the laptop was sending N KB/s: a full line, not the radio` | A large upload caused the losses. |
| `radio RADIO failed (WHY), time N: left alone for N min` | The radio is blamed. `no-connection`: it did not take the computer. `bad-link`: it failed the check. `drops`: it kept losing pings. |
| `radio RADIO: 10 clean minutes, its failures are forgotten` | The radio works again. |
| `trying RADIO ('NAME', N MHz, N dBm): WHY` | It is moving to this radio to test it. |
| `now on RADIO ('NAME', N MHz, N dBm): RESULT` | The move worked. |
| `nothing better works: back to RADIO` | No other radio passed, so it went back. |
| `network ID 'NAME': keeping off: LIST` | The keep-off list changed. |
| `speed check of 'NAME': using RADIO (RESULT), N tested` | The speed check's pick. |
| `speed check of 'NAME' waits until the internet answers` | Often a login page. |
| `nothing else works: reconnecting` | No other radio could be used. |
| `not connected for N s: reconnecting` | There was no connection for that long. |
| `not connected for N s: NAME reconnects by itself, not interfering` | The same, where the system rejoins by itself. |
| `driver looks fine (WHY): not resetting it` | The card shows no fault. |
| `driver suspect after: WHY (FAULT): resetting the driver, level N` | A card reset. The log says "driver" for every kind of reset. |
| `after the driver reset: internet back on RADIO after N s` | The reset helped. |
| `driver suspect (FAULT), but resets did not help lately: left alone until TIME` | The pause after level 2. |
| `driver suspect (FAULT), but card resets are switched off` | `WIFI_GUARD_RESET=off` is set. |
| `the internet answers TCP but not ping on 'NAME': checking with TCP from now on` | The network blocks ping. |

"The laptop" in the log means the computer netwatcher runs on.
