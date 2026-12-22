<!-- How to run the simulated-radio lab, what it touches, and what each variant and test covers. -->
# Simulated-radio lab

The lab tests the real `netwatcher` binary against a real Wi-Fi stack, with radios simulated by the kernel module `mac80211_hwsim`. It needs Linux and root. **It has not been run yet.** The simulation tests in `tests/` cover the decision rules on every OS; the lab covers what they fake: wpa_supplicant, NetworkManager, iwd, D-Bus, DHCP and ICMP.

## Running it

```sh
cargo build --release
sudo lab/lab.sh up wpa
sudo lab/lab-tests.sh                                   # every test the variant supports
sudo lab/lab-tests.sh stronger dies                     # only these
sudo lab/lab-tests.sh /path/to/netwatcher upstream      # another binary
sudo lab/lab.sh down
```

`lab-tests.sh` exits with 0 when nothing failed, 1 when a test failed and 2 when it could not run.

To look around while the lab is up: `sudo lab/lab.sh ns sta iw dev lab-sta link`. The namespaces are `sta` (the station), `watch` (the station as netwatcher sees it), `home` and `hot` (the routers). Logs are in `/run/netwatcher-lab/`.

The scripts can also be started from the GitHub Actions page: the "Lab" workflow, by hand only.

## Requirements

| For | Needed |
|---|---|
| Every variant | bash, iproute2, iw, hostapd, dnsmasq, util-linux, kmod, ping, overlayfs, the `mac80211_hwsim` module |
| The test `qrouter` | nftables |
| `wpa`, `wpa-dbus` | wpa_supplicant and one of udhcpc (also in busybox), dhcpcd or dhclient |
| All but `wpa` | `dbus-daemon` and `dbus-send` |
| `nm*` | NetworkManager with `nmcli`; wpa_supplicant except for `nm-iwd` |
| `nm-nmcli` | `xdg-dbus-proxy` |
| `iwd`, `iwd-dev`, `nm-iwd` | iwd with `iwctl` |

On Ubuntu the kernel module is in `linux-modules-extra-$(uname -r)`, if that package exists for your kernel. Newer kernels include the module already. `up` checks the tools before it changes anything and names what is missing.

## Variants

| Variant | Station |
|---|---|
| `wpa` | wpa_supplicant with its control socket |
| `wpa-dbus` | wpa_supplicant with no control directory, D-Bus only |
| `nm` | NetworkManager, supplicant reachable by socket and D-Bus |
| `nm-nmcli` | NetworkManager, supplicant hidden from the watcher |
| `iwd` | iwd |
| `iwd-dev` | iwd in developer mode (`-E`) |
| `nm-iwd` | NetworkManager on its iwd backend |

## Tests

| Test | What happens | Expected | Skipped on |
|---|---|---|---|
| `stronger` | another radio of the network is much stronger | moves to it | `nm-nmcli`, `iwd`, `nm-iwd` |
| `refuses` | the strongest radio refuses the station | marked, back to the old radio | `nm-nmcli`, `iwd`, `nm-iwd` |
| `deadbox` | the strongest radio has nothing behind it | marked, back to the old radio | `nm-nmcli`, `iwd`, `nm-iwd` |
| `dies` | the radio in use stops passing traffic | marked, moves to the other one | `nm-nmcli`, `iwd`, `nm-iwd` |
| `upstream` | the internet beyond the router goes away | nobody is blamed, no move | |
| `hotspot` | the only radio of a network dies and returns | never locked out | |
| `qrouter` | the router ignores pings | `diagnose` says the link works | |
| `drvfine` | every radio dies, the card is fine | no card reset | |
| `homestronger` | the other name of the same LAN is stronger | switches names | `iwd`, `nm-iwd` |

## What it touches

- Everything runs in private network and mount namespaces. The station has its own `/run`, D-Bus system bus, and copy-on-write `/etc` and `/var/lib`, so the machine's own NetworkManager, saved networks and `resolv.conf` stay as they are.
- Only radios created by `mac80211_hwsim` are ever moved. `up` refuses to start if the module is already loaded.
- `down` stops only processes that carry the lab's token or live in its namespaces, unloads the module if `up` loaded it, and removes `/run/netwatcher-lab`. It works after an `up` that failed halfway.
- For about a second during `up`, the simulated radios exist in the machine's main namespace, and a running NetworkManager or iwd may notice them. Prefer a virtual machine if that matters.
