#!/usr/bin/env bash
# Runs the real netwatcher binary against the simulated-radio lab and checks what it does.
#
#   lab-tests.sh [BINARY] [TEST...]     (as root, after "lab.sh up VARIANT")
#
# BINARY defaults to target/release/netwatcher; an argument with a slash in it is the binary, any
# other names a test. Tests that the variant's Wi-Fi stack cannot support are skipped. The exit
# status is 0 when nothing failed, 1 when a test failed and 2 when the tests could not run.
#
# The radios of "lab-main" are A and B, C is "lab-other" on the same router, HOT is "lab-hotspot".
# Signal follows each access point's transmit power: 23 dBm is heard at -27, 15 at -35, 5 at -45
# and 0 at -50. The watcher runs with GOOD=-35, so that 5 dBm counts as weak.
#
# The test functions are called by name (run_test), which shellcheck cannot follow:
# shellcheck disable=SC2329
set -u
# The watcher refuses files and folders that other users could change.
umask 022
PATH=$PATH:/usr/local/sbin:/usr/sbin:/sbin

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly HERE LAB=$HERE/lab.sh LAB_DIR=/run/netwatcher-lab STA_IF=lab-sta INTERNET=9.9.9.9
readonly WORK=$LAB_DIR/tests
readonly LOG=$WORK/watcher.log DB=$WORK/radios RESETS=$WORK/resets
readonly ALL_TESTS="stronger refuses deadbox dies upstream hotspot qrouter drvfine homestronger"
# Hardware addresses the simulator gives its radios, in creation order (the station has 00).
readonly A=02:00:00:00:01:00 B=02:00:00:00:02:00 C=02:00:00:00:03:00 HOT=02:00:00:00:04:00
VARIANT=""
BIN=""
WATCHER_PID=""
FAILED=0

# ---- access to the lab --------------------------------------------------------------------------

# Prints a message and exits with status 2 (the tests could not run).
# Input: the message. Output: the message on stderr.
die() {
  echo "lab-tests: $*" >&2
  exit 2
}

# Runs a command on the station.
# Input: command and arguments. Output: the command's (lab.sh ns: runs CMD in a namespace).
sta() {
  "$LAB" ns sta "$@"
}

# Runs a command on the home router.
# Input: command and arguments. Output: the command's (lab.sh ns: runs CMD in a namespace).
home() {
  "$LAB" ns home "$@"
}

# Prints the access point interface of a radio.
# Input: radio address. Output: interface name.
ap_of() {
  case $1 in
    "$A") echo lab-ap-a ;;
    "$B") echo lab-ap-b ;;
    "$C") echo lab-ap-c ;;
    "$HOT") echo lab-ap-h ;;
  esac
}

# Runs a hostapd_cli command on a radio's access point.
# Input: radio address, command and arguments. Output: status only.
ap_ctl() {
  local ap
  ap=$(ap_of "$1")
  shift
  hostapd_cli -p "$LAB_DIR/hostapd" -i "$ap" "$@" >/dev/null 2>&1
}

# Sets a home radio's transmit power, and so the signal the station hears.
# Input: radio address, power in dBm. Output: none.
power() {
  home iw dev "$(ap_of "$1")" set txpower fixed "$(($2 * 100))"
}

# Cuts a radio off from its router: it still accepts the station, but nothing answers.
# Input: radio address. Output: none.
cut_off() {
  if [ "$1" = "$HOT" ]; then "$LAB" ns hot ip link set lab-ap-h nomaster
  else home ip link set "$(ap_of "$1")" nomaster
  fi
}

# Undoes cut_off.
# Input: radio address. Output: none.
plug_in() {
  if [ "$1" = "$HOT" ]; then "$LAB" ns hot ip link set lab-ap-h master br-hot
  else home ip link set "$(ap_of "$1")" master br-home
  fi
}

# Makes a radio refuse the station.
# Input: radio address. Output: none.
refuse() {
  ap_ctl "$1" deny_acl ADD_MAC "$(sta cat "/sys/class/net/$STA_IF/address")"
}

# Prints the radio the station is on, as the kernel sees it (works with every Wi-Fi stack).
# Input: none. Output: BSSID, empty when not connected.
bssid() {
  sta iw dev "$STA_IF" link | awk '/^Connected to/ { print $3 }'
}

# Prints the network name the station is on.
# Input: none. Output: SSID, empty when not connected.
ssid() {
  sta iw dev "$STA_IF" link | sed -n 's/^[[:space:]]*SSID: //p'
}

# Tells whether the station reaches the lab's internet.
# Input: none. Output: status 0 when it does.
online() {
  sta ping -c1 -W1 "$INTERNET" >/dev/null 2>&1
}

# Tells whether the station is on a radio.
# Input: radio address. Output: status 0 when it is.
on_radio() {
  [ "$(bssid)" = "$1" ]
}

# Tells whether the watcher's log has a line matching a pattern.
# Input: basic regular expression. Output: status 0 when it has.
logged() {
  grep -q -- "$1" "$LOG" 2>/dev/null
}

# Repeats a check until it succeeds or the time is up.
# Input: seconds, then the check and its arguments. Output: status 0 on success, 1 on timeout.
within() {
  local end=$((SECONDS + $1))
  shift
  until "$@"; do
    [ "$SECONDS" -lt "$end" ] || return 1
    sleep 1
  done
}

# ---- putting the station in place ---------------------------------------------------------------

# Asks the variant's own Wi-Fi stack to join a saved network.
# Input: network name. Output: none; the caller checks where the station ends up.
ask_to_join() {
  local id path
  case $VARIANT in
    wpa)
      id=$(sta wpa_cli -i "$STA_IF" list_networks | awk -F'\t' -v s="$1" '$2 == s { print $1; exit }')
      sta wpa_cli -i "$STA_IF" select_network "$id"
      ;;
    wpa-dbus)
      # Network objects are numbered in the order lab.sh wrote them to the configuration.
      case $1 in lab-main) id=0 ;; lab-other) id=1 ;; *) id=2 ;; esac
      path=$(sta dbus-send --system --print-reply=literal --dest=fi.w1.wpa_supplicant1 \
        /fi/w1/wpa_supplicant1 fi.w1.wpa_supplicant1.GetInterface "string:$STA_IF" | tr -d '[:space:]')
      sta dbus-send --system --print-reply --dest=fi.w1.wpa_supplicant1 "$path" \
        fi.w1.wpa_supplicant1.Interface.SelectNetwork "objpath:$path/Networks/$id"
      ;;
    nm | nm-nmcli | nm-iwd)
      sta nmcli dev wifi rescan ifname "$STA_IF"
      sleep 4
      sta nmcli -w 15 con up id "$1" ifname "$STA_IF"
      ;;
    iwd | iwd-dev)
      sta iwctl station "$STA_IF" scan
      sleep 4
      sta timeout 15 iwctl station "$STA_IF" connect "$1"
      ;;
  esac >/dev/null 2>&1
}

# Puts the station on one radio with internet, whatever the stack: only that access point is on
# the air while it joins. Powers and refusals must be set after this.
# Input: network name, radio address. Output: status 0 when the station is there and online.
place() {
  local r tries=0 ok=0
  for r in "$A" "$B" "$C" "$HOT"; do [ "$r" = "$2" ] || ap_ctl "$r" disable; done
  sleep 1
  while ! on_radio "$2" && [ "$tries" -lt 4 ]; do
    tries=$((tries + 1))
    ask_to_join "$1"
    within 15 on_radio "$2"
  done
  # lab.sh renew: restarts the DHCP client where the Wi-Fi stack has none (another network).
  on_radio "$2" && "$LAB" renew
  within 40 online || ok=1
  for r in "$A" "$B" "$C" "$HOT"; do [ "$r" = "$2" ] || ap_ctl "$r" enable; done
  sleep 2
  for r in "$A" "$B" "$C" "$HOT"; do plug_in "$r"; done
  on_radio "$2" || ok=1
  [ "$ok" = 0 ] || echo "  setup: wanted $2 with internet, the station is on '$(bssid)'"
  return "$ok"
}

# Brings the lab back to its starting state: all radios strong, open to the station and working.
# Input: none. Output: none.
reset_lab() {
  local r mac
  stop_watcher
  mac=$(sta cat "/sys/class/net/$STA_IF/address")
  for r in "$A" "$B" "$C" "$HOT"; do
    ap_ctl "$r" enable
    ap_ctl "$r" deny_acl DEL_MAC "$mac"
    plug_in "$r"
  done
  for r in "$A" "$B" "$C"; do power "$r" 23; done
  home ip addr replace "$INTERNET/32" dev lo
  home nft delete table inet labtest 2>/dev/null
  rm -rf "$WORK"
  mkdir -p "$WORK"
  : > "$WORK/empty.conf"
  # Stands in for the card reset: it only records that one was asked for. $1 is the script's own.
  # shellcheck disable=SC2016
  printf '#!/bin/sh\n# Lab stand-in for a card reset, given the level.\necho "level $1" >> %s\n' \
    "$RESETS" > "$WORK/reset.sh"
  chmod 755 "$WORK/reset.sh"
}

# ---- the watcher --------------------------------------------------------------------------------

# Runs the binary as the watcher on the station would run, with every file inside the lab.
# Input: extra VAR=VALUE settings, "--", then the binary's arguments.
# Output: the binary's; it replaces this shell, so run it in a subshell.
netwatcher() {
  local settings=()
  while [ "$1" != -- ]; do settings+=("$1"); shift; done
  shift
  exec "$LAB" ns watch env WIFI_IF="$STA_IF" WIFI_GUARD_CONF="$WORK/empty.conf" \
    WIFI_GUARD_LOG="$LOG" WIFI_GUARD_DB="$DB" WIFI_GUARD_STATE="$WORK/state" \
    WIFI_GUARD_PID="$WORK/pid" WIFI_GUARD_PING="$INTERNET" WIFI_GUARD_GOOD=-35 \
    WIFI_GUARD_SPEEDN=0 WIFI_GUARD_DRVRESET="$WORK/reset.sh" "${settings[@]}" "$BIN" "$@"
}

# Starts the watcher in the background.
# Input: extra VAR=VALUE settings. Output: WATCHER_PID; status 1 when it logs no start.
start_watcher() {
  (netwatcher "$@" -- run) </dev/null >> "$WORK/watcher.out" 2>&1 &
  WATCHER_PID=$!
  within 15 logged started && return
  echo "  setup: the watcher did not start: $(tail -n 3 "$WORK/watcher.out")"
  return 1
}

# Stops the watcher started by start_watcher, by force after 15 s.
# Input: none. Output: none.
stop_watcher() {
  [ -n "$WATCHER_PID" ] || return 0
  kill "$WATCHER_PID" 2>/dev/null
  # A finished child stays visible to kill -0 only until bash reaps it, which it does here.
  within 15 watcher_gone || kill -9 "$WATCHER_PID" 2>/dev/null
  wait "$WATCHER_PID" 2>/dev/null
  WATCHER_PID=""
}

# Tells whether the watcher has ended.
# Input: none. Output: status 0 when it has.
watcher_gone() {
  ! kill -0 "$WATCHER_PID" 2>/dev/null
}

# Prints how many failures the watcher recorded for a radio.
# Input: radio address. Output: the count, 0 when there is no record.
failures() {
  awk -v b="$1" '$1 == b { n = $2 } END { print n + 0 }' "$DB" 2>/dev/null || echo 0
}

# Tells whether the variant's stack can do what a test needs (the table in docs/platforms.md).
# Input: steer, keepoff or list. Output: status 0 when it can.
can() {
  case $1:$VARIANT in
    steer:wpa | steer:wpa-dbus | steer:nm | steer:iwd-dev) return 0 ;;
    keepoff:wpa | keepoff:wpa-dbus | keepoff:nm) return 0 ;;
    list:iwd | list:nm-iwd) return 1 ;;
    list:*) return 0 ;;
  esac
  return 1
}

# Names what a test needs from the stack.
# Input: test name. Output: a capability for can, or nothing.
needs() {
  case $1 in
    stronger | refuses | deadbox | dies) echo steer ;;
    homestronger) echo list ;;
  esac
}

# ---- tests --------------------------------------------------------------------------------------
# Each test prints one line of detail and returns 0 when the watcher did the right thing.

# A clearly stronger radio of the same name: the watcher moves to it.
# Input: none. Output: detail line, status.
test_stronger() {
  place lab-main "$A" || return 1
  power "$A" 5; power "$C" 0
  start_watcher || return 1
  within 60 logged "now on $B"
  local ok=$?
  on_radio "$B" || ok=1
  echo "  on $(bssid), want $B"
  return "$ok"
}

# The strongest radio refuses the station: it is marked and left alone, and the station goes back.
# Input: none. Output: detail line, status.
test_refuses() {
  place lab-main "$A" || return 1
  power "$A" 5; refuse "$B"
  start_watcher || return 1
  within 100 logged "radio $B failed"
  local ok=$?
  within 40 on_radio "$A" || ok=1
  within 30 online || ok=1
  [ "$(failures "$B")" = 1 ] || ok=1
  if can keepoff; then within 30 logged "keeping off: .*$B" || ok=1; fi
  # The strong radio of the other name is none of its business.
  logged "trying .*lab-other" && ok=1
  echo "  on $(bssid), want $A; failures of B: $(failures "$B"), want 1"
  return "$ok"
}

# The strongest radio connects but nothing answers behind it: marked, and back.
# Input: none. Output: detail line, status.
test_deadbox() {
  place lab-main "$A" || return 1
  power "$A" 5; power "$C" 0; cut_off "$B"
  start_watcher || return 1
  within 90 logged "back to $A"
  local ok=$?
  within 30 on_radio "$A" || ok=1
  within 30 online || ok=1
  [ "$(failures "$B")" = 1 ] || ok=1
  echo "  on $(bssid), want $A; failures of B: $(failures "$B"), want 1"
  return "$ok"
}

# The radio in use stops passing traffic: marked, and the station moves to the other one.
# Input: none. Output: detail line, status.
test_dies() {
  place lab-main "$B" || return 1
  power "$A" 15; power "$C" 0
  start_watcher || return 1
  sleep 25
  logged "trying" && { echo "  moved before anything was wrong"; return 1; }
  cut_off "$B"
  local begun=$SECONDS ok
  within 90 logged "now on $A"
  ok=$?
  [ "$(failures "$B")" -ge 1 ] || ok=1
  echo "  on $(bssid), want $A, $((SECONDS - begun)) s after the radio died"
  return "$ok"
}

# The router works but the internet is gone: nobody is blamed and nothing moves.
# Input: none. Output: detail line, status.
test_upstream() {
  place lab-main "$B" || return 1
  power "$A" 15
  start_watcher || return 1
  sleep 25
  home ip addr del "$INTERNET/32" dev lo
  within 60 logged "not this radio's fault"
  local ok=$?
  on_radio "$B" || ok=1
  [ ! -s "$DB" ] || ok=1
  echo "  on $(bssid), want $B; failed radios on record: $(cat "$DB" 2>/dev/null | wc -l), want 0"
  return "$ok"
}

# A network with a single radio is never locked out, whatever happens to that radio.
# Input: none. Output: detail line, status.
test_hotspot() {
  place lab-hotspot "$HOT" || return 1
  start_watcher || return 1
  sleep 25
  cut_off "$HOT"
  within 120 logged "still no internet after reconnecting\|reconnected on"
  local ok=$?
  sleep 12
  logged "keeping off: .*$HOT" && ok=1
  plug_in "$HOT"
  within 120 online || ok=1
  on_radio "$HOT" || ok=1
  echo "  on $(bssid) '$(ssid)', want $HOT with internet"
  return "$ok"
}

# The router ignores pings but the internet answers: the link counts as working.
# Input: none. Output: detail line, status.
test_qrouter() {
  local out ok=0
  command -v nft >/dev/null || { echo "  setup: nft is not installed"; return 1; }
  place lab-main "$B" || return 1
  home nft -f - <<'EOF' || return 1
table inet labtest {
  chain in {
    type filter hook input priority 0;
    ip daddr 192.168.77.1 icmp type echo-request drop
  }
}
EOF
  out=$(netwatcher -- diagnose 2>&1)
  case $out in *"router answered 0 of 15, internet yes"*) ;; *) ok=1 ;; esac
  echo "  diagnose said: $out"
  return "$ok"
}

# Every radio fails but the card shows no fault: it is the network, so no card reset.
# Input: none. Output: detail line, status.
test_drvfine() {
  place lab-main "$B" || return 1
  power "$A" 15; power "$C" 0
  start_watcher || return 1
  sleep 25
  cut_off "$A"; cut_off "$B"; cut_off "$C"
  within 240 logged "driver looks fine"
  local ok=$?
  [ ! -e "$RESETS" ] || ok=1
  echo "  card resets asked for: $(cat "$RESETS" 2>/dev/null | wc -l), want 0"
  return "$ok"
}

# The other name of the same home network is much stronger: the watcher switches to it.
# Input: none. Output: detail line, status.
test_homestronger() {
  place lab-main "$B" || return 1
  power "$A" 0; power "$B" 0
  start_watcher "WIFI_HOME_NAMES=lab-main|lab-other" WIFI_HOME_CHECK=3 WIFI_HOME_EVERY=15 || return 1
  within 90 logged "on 'lab-other'.*internet yes"
  local ok=$?
  [ "$(ssid)" = lab-other ] || ok=1
  echo "  on '$(ssid)', want 'lab-other'"
  return "$ok"
}

# ---- running them -------------------------------------------------------------------------------

# Runs one test and prints PASS, FAIL (with the end of the watcher's log) or SKIP.
# Input: test name. Output: the result; sets FAILED.
run_test() {
  local need
  need=$(needs "$1")
  if [ -n "$need" ] && ! can "$need"; then
    echo "SKIP $1: $VARIANT cannot do this ($need)"
    return
  fi
  echo "---- $1"
  reset_lab
  if "test_$1"; then
    echo "PASS $1"
  else
    echo "FAIL $1"
    FAILED=1
    [ ! -f "$LOG" ] || tail -n 25 "$LOG" | sed 's/^/      watcher: /'
  fi
}

# Checks the arguments and the lab, then runs the tests.
# Input: the script's arguments. Output: results on stdout; exits 0, 1 or 2 (see the file header).
main() {
  local t
  BIN=$HERE/../target/release/netwatcher
  case ${1:-} in */*) BIN=$1; shift ;; esac
  [ $# -gt 0 ] || read -ra tests <<< "$ALL_TESTS"
  [ $# -eq 0 ] || tests=("$@")
  for t in "${tests[@]}"; do
    [[ " $ALL_TESTS " == *" $t "* ]] || die "unknown test '$t' (known: $ALL_TESTS)"
  done
  [ "$(id -u)" = 0 ] || die "run this as root"
  [ -x "$BIN" ] || die "$BIN is missing: build it with 'cargo build --release' or name another"
  BIN=$(realpath "$BIN")
  VARIANT=$(cat "$LAB_DIR/variant" 2>/dev/null) || die "the lab is not up: run '$LAB up VARIANT' first"
  sta true || die "the lab is not usable: run '$LAB down', then '$LAB up $VARIANT'"

  trap stop_watcher EXIT
  echo "variant $VARIANT, binary $BIN"
  for t in "${tests[@]}"; do run_test "$t"; done
  reset_lab
  exit "$FAILED"
}

main "$@"
