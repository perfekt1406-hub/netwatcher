#!/usr/bin/env bash
# Simulated-radio lab for netwatcher (Linux, root).
#
# Builds five mac80211_hwsim radios, four access points and one station inside private network
# and mount namespaces, so the real binary can be tested against a real Wi-Fi stack without
# touching the machine's own Wi-Fi, NetworkManager, D-Bus, /etc or /run. lab-tests.sh uses it.
#
#   lab.sh up VARIANT      build the lab (variants: see VARIANTS below)
#   lab.sh down            stop everything the lab started (also after a half-failed "up")
#   lab.sh ns NAME CMD...  run CMD in a lab namespace: sta, watch, home or hot
#   lab.sh renew           restart the DHCP client (plain wpa variants; a no-op elsewhere)
#
# Namespaces:
#   sta    the station under test: interface lab-sta, with its own /run, /etc and D-Bus
#   watch  the station as netwatcher sees it (differs from sta only for nm-nmcli)
#   home   router 192.168.77.1/24 with lab-ap-a and lab-ap-b ("lab-main") and lab-ap-c ("lab-other")
#   hot    router 172.20.77.1/28 with lab-ap-h ("lab-hotspot", WPA2/WPA3)
# Both routers answer pings on 9.9.9.9, which plays the internet.
set -u
# The watcher refuses files and folders that other users could change.
umask 022
PATH=$PATH:/usr/local/sbin:/usr/sbin:/sbin

readonly LAB_DIR=/run/netwatcher-lab
readonly VARIANTS="wpa wpa-dbus nm nm-nmcli iwd iwd-dev nm-iwd"
readonly NAMESPACES="watch sta home hot"
readonly STA_IF=lab-sta
readonly INTERNET=9.9.9.9
readonly TOKEN_VAR=NETWATCHER_LAB_TOKEN
# Lab-only passphrases, used nowhere else.
readonly PASS_MAIN=lab-pass-main PASS_OTHER=lab-pass-other PASS_HOT=lab-pass-hotspot

# ---- small helpers ------------------------------------------------------------------------------

# Prints a message and exits with status 1.
# Input: the message. Output: the message on stderr.
die() {
  echo "lab: $*" >&2
  exit 1
}

# Tells whether a command exists.
# Input: a command name. Output: status 0 when it does.
have() {
  command -v "$1" >/dev/null 2>&1
}

# Repeats a command once a second until it succeeds.
# Input: seconds to try, then the command. Output: status 0 on success, 1 on timeout.
wait_for() {
  local left=$1
  shift
  until "$@" >/dev/null 2>&1; do
    left=$((left - 1))
    [ "$left" -gt 0 ] || return 1
    sleep 1
  done
}

# Tells whether the chosen variant is one of the given ones.
# Input: variant names. Output: status 0 when $VARIANT is among them.
variant_is() {
  local v
  for v in "$@"; do [ "$VARIANT" = "$v" ] && return 0; done
  return 1
}

# Finds the iwd daemon, which most distros keep outside PATH.
# Input: none. Output: its path; status 1 when it is not installed.
find_iwd() {
  local f
  for f in "$(command -v iwd 2>/dev/null)" /usr/libexec/iwd /usr/lib/iwd/iwd /usr/lib/iwd; do
    [ -f "$f" ] && [ -x "$f" ] && { echo "$f"; return 0; }
  done
  return 1
}

# Picks the DHCP client for the variants whose Wi-Fi stack brings none.
# Input: none. Output: udhcpc, busybox, dhcpcd or dhclient; status 1 when none is installed.
find_dhcp() {
  if have udhcpc; then echo udhcpc
  elif have busybox && busybox --list 2>/dev/null | grep -qx udhcpc; then echo busybox
  elif have dhcpcd; then echo dhcpcd
  elif have dhclient; then echo dhclient
  else return 1
  fi
}

# Checks everything the variant needs before anything is changed.
# Input: none (reads $VARIANT). Output: status 0, or exits naming all that is missing.
check_tools() {
  local missing="" t
  local tools="ip iw hostapd hostapd_cli dnsmasq modprobe modinfo rmmod nsenter unshare setsid mount ping"
  variant_is wpa && tools="$tools wpa_supplicant wpa_cli"
  variant_is wpa-dbus && tools="$tools wpa_supplicant dbus-daemon dbus-send"
  variant_is nm nm-nmcli && tools="$tools wpa_supplicant dbus-daemon dbus-send NetworkManager nmcli"
  variant_is nm-nmcli && tools="$tools xdg-dbus-proxy"
  variant_is iwd iwd-dev && tools="$tools dbus-daemon dbus-send iwctl"
  variant_is nm-iwd && tools="$tools dbus-daemon dbus-send iwctl NetworkManager nmcli"
  for t in $tools; do have "$t" || missing="$missing $t"; done
  variant_is iwd iwd-dev nm-iwd && { find_iwd >/dev/null || missing="$missing iwd"; }
  variant_is wpa wpa-dbus && { find_dhcp >/dev/null || missing="$missing udhcpc|dhcpcd|dhclient"; }
  [ -z "$missing" ] || die "variant $VARIANT needs these tools, which are not installed:$missing"
  modinfo mac80211_hwsim >/dev/null 2>&1 ||
    die "the kernel module mac80211_hwsim is not available (Ubuntu: try the package linux-modules-extra-$(uname -r))"
}

# ---- processes and namespaces -------------------------------------------------------------------

# Prints a process's start time, which together with its pid identifies it for good.
# Input: pid. Output: field 22 of /proc/PID/stat; status 1 when the process is gone.
start_time() {
  local stat
  stat=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  # The command name may hold spaces, so count fields after its closing parenthesis.
  stat=${stat##*) }
  echo "$stat" | cut -d' ' -f20
}

# Records a process so that it can be recognised later even if its pid is reused.
# Input: file, pid. Output: "PID STARTTIME" in the file.
remember() {
  echo "$2 $(start_time "$2")" > "$1"
}

# Prints the pid recorded by remember, if that very process still runs.
# Input: file. Output: the pid; status 1 when it is gone or was never recorded.
recorded_pid() {
  local pid started
  read -r pid started 2>/dev/null < "$1" || return 1
  [ -n "${started:-}" ] && [ "$(start_time "$pid")" = "$started" ] || return 1
  echo "$pid"
}

# Runs a command in a lab namespace, marked with the lab's token so "down" can recognise it.
# Input: namespace name, command and arguments. Output: the command's own; it replaces this shell.
ns_exec() {
  local name=$1 pid
  shift
  pid=$(recorded_pid "$LAB_DIR/ns.$name") || die "no namespace '$name': is the lab up?"
  exec nsenter -t "$pid" -n -m -- env "$TOKEN_VAR=$(cat "$LAB_DIR/token")" "$@"
}

# Like ns_exec, but returns to the caller.
# Input: namespace name, command and arguments. Output: the command's output and status.
ns() {
  (ns_exec "$@")
}

# Starts a daemon in the station namespace, detached from the caller's terminal.
# Input: log name, command and arguments. Output: LAB_DIR/NAME.log and the process in LAB_DIR/NAME.pid.
spawn() {
  local name=$1
  shift
  (ns_exec sta setsid "$@") </dev/null >> "$LAB_DIR/$name.log" 2>&1 &
  remember "$LAB_DIR/$name.pid" $!
}

# Tells whether a process has left the network or mount namespace of this shell.
# Input: pid, kind (net or mnt). Output: status 0 when its namespace differs from ours.
has_own_ns() {
  local theirs
  theirs=$(readlink "/proc/$1/ns/$2") || return 1
  [ -n "$theirs" ] && [ "$theirs" != "$(readlink "/proc/$$/ns/$2")" ]
}

# Creates a network and mount namespace, held open by a sleeping process.
# Input: namespace name. Output: LAB_DIR/ns.NAME; exits on failure.
make_ns() {
  local pid
  env "$TOKEN_VAR=$(cat "$LAB_DIR/token")" unshare -n -m --propagation private \
    sleep 2147483647 </dev/null >/dev/null 2>&1 &
  pid=$!
  wait_for 5 has_own_ns "$pid" net || die "could not create the namespace '$1'"
  remember "$LAB_DIR/ns.$1" "$pid"
  # unshare sets the mount propagation after it entered the namespaces; "sleep" means it is done.
  wait_for 5 grep -qx sleep "/proc/$pid/comm" || die "the namespace '$1' did not settle"
  ns "$1" ip link set lo up || die "could not set up the namespace '$1'"
}

# Lists the lab's processes: those carrying its token, and any inside its live network namespaces.
# Input: "all", or "workers" to leave out the namespace holders. Output: one pid per line.
lab_pids() {
  local token holders=" " nets=" " name pid dir net
  token=$(cat "$LAB_DIR/token" 2>/dev/null) || return 0
  [ -n "$token" ] || return 0
  for name in $NAMESPACES; do
    pid=$(recorded_pid "$LAB_DIR/ns.$name") || continue
    holders="$holders$pid "
    # Never treat this shell's own network as the lab's.
    has_own_ns "$pid" net && nets="$nets$(readlink "/proc/$pid/ns/net") "
  done
  for dir in /proc/[0-9]*; do
    pid=${dir#/proc/}
    [ "$pid" = "$$" ] || [ "$pid" = "$BASHPID" ] && continue
    case $1$holders in workers*" $pid "*) continue ;; esac
    net=$(readlink "$dir/ns/net" 2>/dev/null)
    if [ -n "$net" ] && [[ $nets == *" $net "* ]]; then
      echo "$pid"
    elif tr '\0' '\n' 2>/dev/null < "$dir/environ" | grep -qxF "$TOKEN_VAR=$token"; then
      echo "$pid"
    fi
  done 2>/dev/null
}

# Stops the lab's processes: asks first, then kills what is left after 5 s.
# Input: "all" or "workers" (see lab_pids). Output: none.
stop_pids() {
  local signal pid pids i
  for signal in TERM KILL; do
    for i in 1 2 3 4 5; do
      pids=$(lab_pids "$1")
      [ -n "$pids" ] || return 0
      # Signal once, then only wait: a second TERM makes some daemons skip their cleanup.
      [ "$i" = 1 ] && for pid in $pids; do kill -s "$signal" "$pid" 2>/dev/null; done
      sleep 1
    done
  done
}

# ---- radios, access points and routers ----------------------------------------------------------

# Lists the simulated radios. Real radios can never match: only the simulator's device path does.
# Input: none. Output: phy names, ordered by hardware address (02:00:00:00:00:00 first).
sim_phys() {
  local p
  for p in /sys/class/ieee80211/*; do
    case $(readlink -f "$p") in
      */mac80211_hwsim/*) echo "$(cat "$p/macaddress") ${p##*/}" ;;
    esac
  done | sort | cut -d' ' -f2
}

# Loads the simulator with five radios.
# Input: none. Output: a marker that the module is ours to unload; exits on failure.
load_radios() {
  local count
  [ ! -d /sys/module/mac80211_hwsim ] ||
    die "mac80211_hwsim is already loaded by something else: unload it first (rmmod mac80211_hwsim)"
  : > "$LAB_DIR/module-loaded"
  modprobe mac80211_hwsim radios=5 || die "could not load mac80211_hwsim"
  # Let udev finish renaming before the interfaces are moved away.
  if have udevadm; then udevadm settle --timeout=5; else sleep 1; fi
  count=$(sim_phys | wc -l)
  [ "$count" -eq 5 ] || die "expected 5 simulated radios, found $count"
}

# Prints the interface of a radio inside a namespace.
# Input: namespace, phy name. Output: the interface name, empty when it has none.
phy_iface() {
  ns "$1" iw dev | awk -v want="phy#${2#phy}" '
    /^phy#/ { here = ($1 == want) }
    here && $1 == "Interface" { print $2; exit }'
}

# Moves a simulated radio into a namespace and names its interface.
# Input: phy, namespace, interface name. Output: none; exits on failure.
place_radio() {
  local old
  iw phy "$1" set netns "$(recorded_pid "$LAB_DIR/ns.$2")" || die "could not move $1 to '$2'"
  old=$(phy_iface "$2" "$1")
  if [ -z "$old" ]; then
    # A Wi-Fi daemon of the machine may have removed the default interface.
    ns "$2" iw phy "$1" interface add "$3" type managed || die "could not create $3"
  elif [ "$old" != "$3" ]; then
    ns "$2" ip link set "$old" down
    ns "$2" ip link set "$old" name "$3" || die "could not rename $old to $3"
  fi
}

# Sets up one router: bridge, "internet" address and DHCP server.
# Input: namespace, bridge, bridge MAC, address/prefix, DHCP range. Output: none; exits on failure.
start_router() {
  ns "$1" ip link add "$2" type bridge || die "could not create the bridge $2"
  # A fixed address: otherwise it changes when a port leaves, which looks like a dead router.
  ns "$1" ip link set "$2" address "$3"
  ns "$1" ip addr add "$4" dev "$2"
  ns "$1" ip link set "$2" up
  ns "$1" ip addr add "$INTERNET/32" dev lo
  # Port 0: no DNS. The watcher needs none, and nothing in the lab resolves names.
  ns "$1" dnsmasq --conf-file=/dev/null --user=root --port=0 --interface="$2" --bind-interfaces \
    --dhcp-range="$5,12h" --dhcp-authoritative --no-ping --dhcp-leasefile="$LAB_DIR/leases.$1" \
    --pid-file="$LAB_DIR/dnsmasq.$1.pid" --log-facility="$LAB_DIR/dnsmasq.$1.log" ||
    die "dnsmasq failed in '$1'"
}

# Starts one access point.
# Input: namespace, interface, network name, channel, key management, passphrase, bridge.
# Output: hostapd running with its control socket in LAB_DIR/hostapd; exits on failure.
start_ap() {
  local conf=$LAB_DIR/$2.conf
  {
    printf '%s\n' "interface=$2" "driver=nl80211" "bridge=$7" "ctrl_interface=$LAB_DIR/hostapd"
    printf '%s\n' "ssid=$3" "hw_mode=g" "channel=$4"
    printf '%s\n' "wpa=2" "wpa_key_mgmt=$5" "rsn_pairwise=CCMP" "wpa_passphrase=$6"
    # Protected management frames are required for WPA3 and optional for WPA2 clients.
    case $5 in *SAE*) printf '%s\n' "ieee80211w=1" "sae_password=$6" ;; esac
  } > "$conf"
  ns "$1" hostapd -B -P "$LAB_DIR/$2.pid" -f "$LAB_DIR/$2.log" "$conf" >/dev/null ||
    die "hostapd failed for $2, see $LAB_DIR/$2.log"
}

# ---- station ------------------------------------------------------------------------------------

# Gives the station private system directories, so no daemon in it can reach or change the
# machine's own (D-Bus socket, NetworkManager state, saved networks, resolv.conf).
# Input: none. Output: mounts in the station namespace only; exits on failure.
isolate_station() {
  mkdir -p "$LAB_DIR"/{sta-run/netwatcher-lab,sta-run/dbus,etc-upper,etc-work,var-upper,var-work}
  # /sys is read-only on purpose: NetworkManager then does not wait for udev, which has no
  # knowledge of this namespace.
  ns sta sh -eu -c '
    lab=$1
    mount -t overlay overlay -o "lowerdir=/etc,upperdir=$lab/etc-upper,workdir=$lab/etc-work" /etc
    mount -t overlay overlay -o "lowerdir=/var/lib,upperdir=$lab/var-upper,workdir=$lab/var-work" /var/lib
    # Empty state for the daemons under test: none may see the networks saved on this machine.
    for d in NetworkManager iwd dhcp dhcpcd dhclient; do
      mkdir -p "/var/lib/$d"
      mount -t tmpfs -o mode=0755 tmpfs "/var/lib/$d"
    done
    mount -t sysfs -o ro sysfs /sys
    mount --bind "$lab" "$lab/sta-run/netwatcher-lab"
    mount --rbind "$lab/sta-run" /run
    [ -L /var/run ] || mount --rbind /run /var/run
    rm -f /etc/resolv.conf
    : > /etc/resolv.conf
  ' sh "$LAB_DIR" || die "could not isolate the station (is overlayfs available?)"
}

# Starts the station's private D-Bus system bus at the standard path.
# Input: none. Output: dbus-daemon running; exits on failure.
start_dbus() {
  # Everything in here is a lab process run by root, so the policy allows all. There are no
  # service directories, so nothing can be started on demand.
  cat > "$LAB_DIR/dbus.conf" <<'EOF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<!-- Private system bus of the netwatcher lab, written by lab.sh. -->
<busconfig>
  <type>system</type>
  <listen>unix:path=/run/dbus/system_bus_socket</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow user="*"/>
    <allow own="*"/>
    <allow send_type="method_call"/>
    <allow send_type="signal"/>
    <allow send_requested_reply="true" send_type="method_return"/>
    <allow send_requested_reply="true" send_type="error"/>
    <allow receive_type="method_call"/>
    <allow receive_type="method_return"/>
    <allow receive_type="error"/>
    <allow receive_type="signal"/>
  </policy>
</busconfig>
EOF
  spawn dbus dbus-daemon --nofork --nopidfile --config-file="$LAB_DIR/dbus.conf"
  wait_for 10 test -S "$LAB_DIR/sta-run/dbus/system_bus_socket" ||
    die "the private D-Bus did not start, see $LAB_DIR/dbus.log"
}

# Waits until a service is on the station's bus.
# Input: bus name, log name to point at. Output: none; exits when it does not appear.
wait_bus_name() {
  wait_for 20 ns sta dbus-send --system --print-reply --dest=org.freedesktop.DBus / \
    org.freedesktop.DBus.GetNameOwner "string:$1" || die "$1 did not start, see $LAB_DIR/$2.log"
}

# Prints one network block for wpa_supplicant.
# Input: network name, passphrase, disabled (0 or 1). Output: the block.
wpa_network() {
  printf 'network={\n  ssid="%s"\n  psk="%s"\n  disabled=%s\n}\n' "$1" "$2" "$3"
}

# Starts wpa_supplicant on its own (variants wpa and wpa-dbus).
# Input: none. Output: wpa_supplicant running with the three networks saved; exits on failure.
start_wpa() {
  local conf=$LAB_DIR/wpa.conf
  {
    # wpa-dbus gets no control directory at all, as on distros that build it for D-Bus only.
    variant_is wpa && echo "ctrl_interface=/run/wpa_supplicant"
    wpa_network lab-main "$PASS_MAIN" 0
    wpa_network lab-other "$PASS_OTHER" 1
    wpa_network lab-hotspot "$PASS_HOT" 1
  } > "$conf"
  chmod 600 "$conf"
  if variant_is wpa; then
    spawn wpa wpa_supplicant -i "$STA_IF" -c "$conf"
    wait_for 10 ns sta wpa_cli -i "$STA_IF" ping || die "wpa_supplicant failed, see $LAB_DIR/wpa.log"
  else
    spawn wpa wpa_supplicant -u -i "$STA_IF" -c "$conf"
    wait_bus_name fi.w1.wpa_supplicant1 wpa
  fi
}

# Starts (or restarts) the DHCP client of the plain wpa variants with an empty address.
# Input: none. Output: the client running, recorded in LAB_DIR/dhcp.pid.
start_dhcp() {
  local client pid
  client=$(find_dhcp) || die "no DHCP client (udhcpc, dhcpcd or dhclient)"
  if pid=$(recorded_pid "$LAB_DIR/dhcp.pid"); then
    kill "$pid" 2>/dev/null
    wait_for 5 test ! -d "/proc/$pid" || kill -9 "$pid" 2>/dev/null
  fi
  ns sta ip -4 addr flush dev "$STA_IF"
  case $client in
    udhcpc | busybox)
      write_udhcpc_script
      if [ "$client" = busybox ]; then set -- busybox udhcpc; else set -- udhcpc; fi
      spawn dhcp "$@" -f -i "$STA_IF" -s "$LAB_DIR/udhcpc.sh" -t 3 -T 1 -A 2
      ;;
    dhcpcd)
      printf '%s\n' "ipv4only" "noipv4ll" "noarp" "nohook resolv.conf" > "$LAB_DIR/dhcpcd.conf"
      spawn dhcp dhcpcd -B -f "$LAB_DIR/dhcpcd.conf" "$STA_IF"
      ;;
    dhclient) spawn dhcp dhclient -4 -d "$STA_IF" ;;
  esac
}

# Writes the script udhcpc calls with a new lease.
# Input: none. Output: LAB_DIR/udhcpc.sh.
write_udhcpc_script() {
  cat > "$LAB_DIR/udhcpc.sh" <<'EOF'
#!/bin/sh
# Applies a udhcpc lease in the netwatcher lab, written by lab.sh.
# Input: event name as $1, lease in the environment. Output: address and default route.
case $1 in
  deconfig) ip -4 addr flush dev "$interface"; ip link set "$interface" up ;;
  bound | renew)
    ip addr replace "$ip/$mask" dev "$interface"
    ip route replace default via "${router%% *}" dev "$interface"
    ;;
esac
EOF
  chmod 755 "$LAB_DIR/udhcpc.sh"
}

# Starts iwd with the three networks saved.
# Input: none (reads $VARIANT). Output: iwd running; exits on failure.
start_iwd() {
  local daemon own_dhcp=true
  daemon=$(find_iwd) || die "iwd is not installed"
  # With NetworkManager on top, NetworkManager does DHCP.
  variant_is nm-iwd && own_dhcp=false
  ns sta sh -eu -c '
    mkdir -p /etc/iwd
    {
      printf "[General]\nEnableNetworkConfiguration=%s\n" "$1"
      printf "[Network]\nNameResolvingService=none\n"
      # Keep the interface the lab named; iwd would replace it with its own.
      printf "[DriverQuirks]\nDefaultInterface=*\n"
    } > /etc/iwd/main.conf
    umask 077
    printf "[Security]\nPassphrase=%s\n" "$2" > /var/lib/iwd/lab-main.psk
    printf "[Security]\nPassphrase=%s\n[Settings]\nAutoConnect=false\n" "$3" > /var/lib/iwd/lab-other.psk
    printf "[Security]\nPassphrase=%s\n[Settings]\nAutoConnect=false\n" "$4" > /var/lib/iwd/lab-hotspot.psk
  ' sh "$own_dhcp" "$PASS_MAIN" "$PASS_OTHER" "$PASS_HOT" || die "could not write the iwd settings"
  # -E is developer mode: it adds the StationDebug interface with Roam and per-radio lists.
  if variant_is iwd-dev; then set -- "$daemon" -E; else set -- "$daemon"; fi
  spawn iwd "$@"
  wait_bus_name net.connman.iwd iwd
}

# Prints a NetworkManager profile.
# Input: network name, passphrase, autoconnect (true or false). Output: the keyfile text.
nm_profile() {
  # The unlimited DHCP timeout keeps the link up while a test has the router dead, so that the
  # watcher and not NetworkManager reacts.
  cat <<EOF
[connection]
id=$1
type=wifi
autoconnect=$3
[wifi]
ssid=$1
[wifi-security]
key-mgmt=wpa-psk
psk=$2
[ipv4]
method=auto
dhcp-timeout=2147483647
[ipv6]
method=disabled
EOF
}

# Starts NetworkManager, and under it wpa_supplicant unless the iwd backend is used.
# Input: none (reads $VARIANT). Output: NetworkManager running; exits on failure.
start_nm() {
  local backend=wpa_supplicant etc=$LAB_DIR/nm-etc
  variant_is nm-iwd && backend=iwd
  mkdir -p "$etc/system-connections" "$etc/empty"
  cat > "$etc/NetworkManager.conf" <<EOF
[main]
plugins=keyfile
dhcp=internal
dns=none
auth-polkit=false
hostname-mode=none
no-auto-default=*
[keyfile]
path=$etc/system-connections
[connectivity]
enabled=false
[connection]
wifi.cloned-mac-address=permanent
[device]
wifi.backend=$backend
wifi.scan-rand-mac-address=no
EOF
  nm_profile lab-main "$PASS_MAIN" true > "$etc/system-connections/lab-main.nmconnection"
  nm_profile lab-other "$PASS_OTHER" false > "$etc/system-connections/lab-other.nmconnection"
  nm_profile lab-hotspot "$PASS_HOT" false > "$etc/system-connections/lab-hotspot.nmconnection"
  chmod 600 "$etc"/system-connections/*
  if variant_is nm nm-nmcli; then
    # NetworkManager cannot have D-Bus start the supplicant here, so it must be there first.
    if variant_is nm; then set -- -O /run/wpa_supplicant; else set --; fi
    spawn wpa wpa_supplicant -u "$@"
    wait_bus_name fi.w1.wpa_supplicant1 wpa
  fi
  ns sta mkdir -p /run/NetworkManager
  spawn nm NetworkManager --no-daemon --config="$etc/NetworkManager.conf" \
    --config-dir="$etc/empty" --system-config-dir="$etc/empty"
  wait_bus_name org.freedesktop.NetworkManager nm
}

# Creates the "watch" view of the station. For nm-nmcli the supplicant is hidden from it: a
# filtering proxy that passes only NetworkManager takes the place of the bus socket.
# Input: none. Output: LAB_DIR/ns.watch; exits on failure.
make_watch_view() {
  local pid
  if ! variant_is nm-nmcli; then
    cp "$LAB_DIR/ns.sta" "$LAB_DIR/ns.watch"
    return
  fi
  spawn proxy xdg-dbus-proxy unix:path=/run/dbus/system_bus_socket "$LAB_DIR/filtered-bus" \
    --filter --talk=org.freedesktop.NetworkManager
  wait_for 10 test -S "$LAB_DIR/filtered-bus" || die "xdg-dbus-proxy failed, see $LAB_DIR/proxy.log"
  (ns_exec sta unshare -m --propagation private sh -c \
    'mount --bind "$1" /run/dbus/system_bus_socket && exec sleep 2147483647' sh "$LAB_DIR/filtered-bus") \
    </dev/null >> "$LAB_DIR/proxy.log" 2>&1 &
  pid=$!
  # The holder becomes "sleep" only once the mount is in place.
  wait_for 5 grep -qx sleep "/proc/$pid/comm" || die "could not hide the supplicant from the watcher"
  remember "$LAB_DIR/ns.watch" "$pid"
}

# ---- commands -----------------------------------------------------------------------------------

# Builds the lab.
# Input: none (reads $VARIANT). Output: a station with internet on lab-main; exits on failure.
up() {
  local name phy_sta phy_a phy_b phy_c phy_h
  [ ! -e "$LAB_DIR" ] || die "the lab is already up, or an earlier 'up' failed: run '$0 down' first"
  check_tools
  mkdir -m 755 "$LAB_DIR" || die "could not create $LAB_DIR"
  mkdir "$LAB_DIR/hostapd"
  cat /proc/sys/kernel/random/uuid > "$LAB_DIR/token"
  echo "$VARIANT" > "$LAB_DIR/variant"
  for name in sta home hot; do make_ns "$name"; done

  load_radios
  { read -r phy_sta; read -r phy_a; read -r phy_b; read -r phy_c; read -r phy_h; } < <(sim_phys)
  place_radio "$phy_sta" sta "$STA_IF"
  place_radio "$phy_a" home lab-ap-a
  place_radio "$phy_b" home lab-ap-b
  place_radio "$phy_c" home lab-ap-c
  place_radio "$phy_h" hot lab-ap-h

  start_router home br-home 02:00:00:00:a0:01 192.168.77.1/24 192.168.77.100,192.168.77.150
  start_router hot br-hot 02:00:00:00:a0:02 172.20.77.1/28 172.20.77.2,172.20.77.14
  start_ap home lab-ap-a lab-main 1 WPA-PSK "$PASS_MAIN" br-home
  start_ap home lab-ap-b lab-main 6 WPA-PSK "$PASS_MAIN" br-home
  start_ap home lab-ap-c lab-other 11 WPA-PSK "$PASS_OTHER" br-home
  start_ap hot lab-ap-h lab-hotspot 3 "WPA-PSK SAE" "$PASS_HOT" br-hot

  isolate_station
  variant_is wpa || start_dbus
  case $VARIANT in
    wpa | wpa-dbus) start_wpa; start_dhcp ;;
    nm | nm-nmcli) start_nm ;;
    iwd | iwd-dev) start_iwd ;;
    nm-iwd) start_iwd; start_nm ;;
  esac
  make_watch_view
  wait_for 45 ns sta ping -c1 -W1 "$INTERNET" ||
    die "the station got no internet; logs are in $LAB_DIR (then run '$0 down')"
  echo "lab up: $VARIANT"
}

# Tears the lab down. Safe to run at any time, including when "up" stopped halfway.
# Input: none. Output: status 0, or 1 when the simulator could not be unloaded.
down() {
  local ours=no
  [ -d "$LAB_DIR" ] || { echo "lab down (it was not up)"; return 0; }
  [ -e "$LAB_DIR/module-loaded" ] && ours=yes
  stop_pids workers
  # Unload the radios while they are still in the lab's namespaces, so they do not reappear in
  # the machine's own. rmmod and not "modprobe -r", which could also unload mac80211.
  [ "$ours" = yes ] && [ -d /sys/module/mac80211_hwsim ] && wait_for 5 rmmod mac80211_hwsim
  stop_pids all
  if [ "$ours" = yes ] && [ -d /sys/module/mac80211_hwsim ] && ! wait_for 5 rmmod mac80211_hwsim; then
    die "mac80211_hwsim is still in use; run '$0 down' again"
  fi
  # The lab's mounts lived in its namespaces and are gone with them.
  rm -rf --one-file-system "$LAB_DIR" 2>/dev/null || rm -rf "$LAB_DIR"
  echo "lab down"
}

# Prints how to use the script and exits with status 2.
# Input: none. Output: the usage on stderr.
usage() {
  echo "usage: $0 up VARIANT | down | ns NAME CMD... | renew" >&2
  echo "variants: $VARIANTS" >&2
  exit 2
}

# Runs the command given on the command line.
# Input: the script's arguments. Output: the command's.
main() {
  local command=${1:-}
  [ $# -gt 0 ] && shift
  case $command in
    up | down | ns | renew) [ "$(id -u)" = 0 ] || die "run this as root" ;;
    *) usage ;;
  esac
  VARIANT=$(cat "$LAB_DIR/variant" 2>/dev/null)
  case $command in
    up)
      VARIANT=${1:-}
      [[ -n $VARIANT && " $VARIANTS " == *" $VARIANT "* ]] || usage
      up
      ;;
    down) down ;;
    ns) [ $# -ge 2 ] || usage; ns_exec "$@" ;;
    renew) if variant_is wpa wpa-dbus; then start_dhcp; fi ;;
  esac
}

# Sourcing the file defines the functions without running anything.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then main "$@"; fi
