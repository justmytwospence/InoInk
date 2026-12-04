#!/bin/sh
# Tests for install, update, rollback, removal and the launcher, using a fake Kobo directory and
# stub system commands. Never touches real processes or devices.
#   tests/package.sh            (optionally: tests/package.sh dist/inoink-<v>-kobo.tar.gz to also check a real package)
set -u
cd "$(dirname "$0")/.."
export INOINK_NO_EJECT=1
ROOT=$PWD
FAILS=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; FAILS=$((FAILS+1)); }
check() { # description command...
	d=$1; shift
	if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi
}
check_not() { d=$1; shift; if "$@" >/dev/null 2>&1; then bad "$d"; else ok "$d"; fi; }

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

make_pkg() { # version -> $WORK/pkg-<version>.tar.gz
	v=$1
	p="$WORK/stage-$v"
	mkdir -p "$p/inoink/release/scripts" "$p/inoink/dispatch"
	printf '%s\n' "$v" > "$p/inoink/VERSION"
	printf '#!/bin/sh\necho "inoink %s ran fl=$INOINK_FL_WHITE wifi=$INOINK_WIFI notice=$INOINK_NOTICE" >> "$INOINK_DATA/ran.log"\n[ -n "${FAKE_EXIT:-}" ] && exit "$FAKE_EXIT"\nexit 0\n' "$v" > "$p/inoink/release/inoink"
	cp contrib/inoink/inoink-run.sh "$p/inoink/release/inoink-run.sh"
	printf '#!/bin/sh\necho restored >> "$INOINK_DATA/nickel.log"\n' > "$p/inoink/release/nickel.sh"
	cp contrib/inoink/inoink-dispatch.sh "$p/inoink/dispatch/inoink.sh"
	cp contrib/inoink/inoink.nm "$p/inoink/dispatch/inoink.nm"
	chmod +x "$p"/inoink/release/* "$p/inoink/dispatch/inoink.sh"
	sh scripts/release-manifest.sh "$p/inoink/release"
	tar -czf "$WORK/pkg-$v.tar.gz" -C "$p" inoink
}

KOBO="$WORK/kobo"
mkdir -p "$KOBO/.kobo" "$KOBO/.adds/nm" "$KOBO/.adds/other"
echo "SN,x,4.46.23852,x,x,00000000390" > "$KOBO/.kobo/version"
echo keep > "$KOBO/.adds/other/file"
make_pkg 1.0.0
make_pkg 1.1.0
make_pkg 1.2.0

# --- install ---------------------------------------------------------------------------------
check_not "refuses a directory that is not a Kobo" sh scripts/install-inoink.sh "$WORK/pkg-1.0.0.tar.gz" "$WORK"
check "installs 1.0.0 with the launcher entry" sh scripts/install-inoink.sh "$WORK/pkg-1.0.0.tar.gz" "$KOBO" --menu
B="$KOBO/.adds/inoink"
apply_update() { INOINK_UPDATE_ONLY=1 sh "$B/current/inoink.sh" > /dev/null 2>&1 < /dev/null; }
check "the computer copies only the package, its checksum and the entry point" test -f "$B/INSTALL.TGZ" -a -f "$B/INSTALL.SUM" -a ! -d "$B/releases/1.0.0"
apply_update
check "the Kobo installs it: active release is 1.0.0" test "$(cat "$B/active-release")" = 1.0.0
check "the package is removed once installed" test ! -e "$B/INSTALL.TGZ" -a ! -e "$B/INSTALL.SUM"
check "launcher menu entry written" test -f "$KOBO/.adds/nm/inoink"
check "unrelated launcher entries and apps untouched" test "$(cat "$KOBO/.adds/other/file")" = keep

# User data survives an update, the previous release is kept, older ones are pruned.
echo "my data" > "$B/data/inoink.db"
check "updates to 1.1.0" sh scripts/install-inoink.sh "$WORK/pkg-1.1.0.tar.gz" "$KOBO"
apply_update
check "data preserved across update" test "$(cat "$B/data/inoink.db")" = "my data"
check "previous release recorded" test "$(cat "$B/previous-release")" = 1.0.0
mkdir -p "$B/releases/FSCK0000.000"
check "updates to 1.2.0" sh scripts/install-inoink.sh "$WORK/pkg-1.2.0.tar.gz" "$KOBO"
apply_update
check "disk-check leftovers among releases are removed" test ! -e "$B/releases/FSCK0000.000"
check "release two versions back is pruned" test ! -d "$B/releases/1.0.0"
check "previous release (1.1.0) kept for rollback" test -d "$B/releases/1.1.0"
check "no staging directories left behind" test -z "$(ls -A "$B/releases" | grep '^\.' || true)"

# An unfinished or damaged copy is never installed.
cp "$WORK/pkg-1.0.0.tar.gz" "$B/INSTALL.TGZ"
apply_update
check "a package without its checksum waits" test -f "$B/INSTALL.TGZ" -a "$(cat "$B/active-release")" = 1.2.0
echo "0 0" > "$B/INSTALL.SUM"
apply_update
check "a package with a wrong checksum is discarded" test ! -e "$B/INSTALL.TGZ" -a "$(cat "$B/active-release")" = 1.2.0

# --- package safety ----------------------------------------------------------------------------
EVIL="$WORK/evil"
mkdir -p "$EVIL/inoink/release" "$EVIL/inoink/dispatch"
echo "../../escape" > "$EVIL/inoink/VERSION"
tar -czf "$WORK/evil.tar.gz" -C "$EVIL" inoink
check_not "rejects a package with a traversal version name" sh scripts/install-inoink.sh "$WORK/evil.tar.gz" "$KOBO"
check "nothing escaped the install directory" test ! -e "$KOBO/.adds/escape"
cp "$WORK/evil.tar.gz" "$B/INSTALL.TGZ"; cksum < "$WORK/evil.tar.gz" > "$B/INSTALL.SUM"
apply_update
check "the Kobo also refuses a traversal version name" test ! -e "$KOBO/.adds/escape" -a "$(cat "$B/active-release")" = 1.2.0 -a ! -e "$B/INSTALL.TGZ"

# --- dispatcher ----------------------------------------------------------------------------------
export FAKE=1
OUT=$(sh "$B/current/inoink.sh" 2>&1 < /dev/null)
sleep 2
check "dispatcher launches the active release" grep -q "inoink 1.2.0 ran" "$B/data/ran.log"

echo "../../etc" > "$B/active-release"
rm -f "$B/data/ran.log"
sh "$B/current/inoink.sh" > /dev/null 2>&1 < /dev/null
sleep 2
check "a hostile active-release name falls back to the previous release" grep -q "inoink 1.1.0 ran" "$B/data/ran.log"
echo "../../etc" > "$B/previous-release"
check_not "no valid release: dispatcher fails cleanly" sh "$B/current/inoink.sh"
printf '1.2.0\n' > "$B/active-release"; printf '1.1.0\n' > "$B/previous-release"

# --- start-up self-check: damaged releases ------------------------------------------------------
STUBS="$WORK/stubs"
mkdir -p "$STUBS"
for c in killall sync pidof reboot poweroff; do printf '#!/bin/sh\necho "%s $*" >> "%s/calls.log"\n' "$c" "$WORK" > "$STUBS/$c"; chmod +x "$STUBS/$c"; done
rm -rf /tmp/inoink.lock
dispatch() { rm -f "$B/data/ran.log" "$WORK/calls.log"; PATH="$STUBS:$PATH" sh "$B/current/inoink.sh" "$@" 2>&1 < /dev/null; }
R2="$B/releases/1.2.0"
check "the release carries a manifest of its files" grep -q " inoink-run.sh\$" "$R2/MANIFEST"
check "--check passes for an intact release" dispatch --check
dispatch > /dev/null; sleep 1
check "an intact release starts without a notice" grep -q "inoink 1.2.0 ran .*notice=\$" "$B/data/ran.log"

mv "$R2/nickel.sh" "$WORK/nickel.sh.bak"
dispatch > /dev/null; sleep 1
check "a missing file falls back to the previous release" grep -q "inoink 1.1.0 ran" "$B/data/ran.log"
check "the fallback tells the app why" grep -q "notice=InoInk 1.2.0 is damaged, so 1.1.0 started" "$B/data/ran.log"
check "the log names the missing file" grep -q "1.2.0' cannot start: some of its files are missing or damaged (nickel.sh)" "$B/data/inoink.log"
check "--check still passes with a usable previous release" dispatch --check
mv "$WORK/nickel.sh.bak" "$R2/nickel.sh"

cp "$R2/inoink-run.sh" "$WORK/run.bak"; echo "# truncated" > "$R2/inoink-run.sh"
dispatch > /dev/null; sleep 1
check "a file with the wrong size counts as damaged" grep -q "inoink 1.1.0 ran" "$B/data/ran.log"
cp "$B/releases/1.1.0/inoink" "$WORK/inoink-1.1.0.bak"; rm "$B/releases/1.1.0/inoink"
check_not "--check fails when no release can start" dispatch --check
check "--check stops nothing" test ! -e "$WORK/calls.log"
check "--why explains and asks for a reinstall" sh -c "PATH='$STUBS:$PATH' sh '$B/current/inoink.sh' --why | grep -q \"InoInk can't start: some of its files are missing or damaged (inoink-run.sh)\" && PATH='$STUBS:$PATH' sh '$B/current/inoink.sh' --why | grep -q 'Reinstall it'"
check "--why fits NickelMenu's 500-character message" test "$(dispatch --why | wc -c)" -le 500
check_not "a normal start with nothing usable fails" sh -c "PATH='$STUBS:$PATH' sh '$B/current/inoink.sh' > /dev/null 2>&1 < /dev/null"
check "Nickel is never stopped when nothing can start" test ! -e "$WORK/calls.log"
check "nothing ran" test ! -e "$B/data/ran.log"
cp "$WORK/run.bak" "$R2/inoink-run.sh"; cp "$WORK/inoink-1.1.0.bak" "$B/releases/1.1.0/inoink"
check "--why says all is well once repaired" sh -c "PATH='$STUBS:$PATH' sh '$B/current/inoink.sh' --why | grep -q 'ready to start'"

# A release that failed to load (status 127) is not started again until it is reinstalled.
rm -rf /tmp/inoink.lock
PATH="$STUBS:$PATH" INOINK_DATA="$B/data" FAKE_EXIT=127 sh "$R2/inoink-run.sh" > /dev/null 2>&1 < /dev/null; sleep 1
check "a loader failure marks the release" test -f "$R2/LOADFAIL"
dispatch > /dev/null; sleep 1
check "a release that failed to load falls back to the previous one" grep -q "inoink 1.1.0 ran" "$B/data/ran.log"
check "--why mentions a device report when loading fails" sh -c "printf '%s\n' 1.2.0 > '$B/previous-release'; PATH='$STUBS:$PATH' sh '$B/current/inoink.sh' --why | grep -q 'Device report'"
printf '1.1.0\n' > "$B/previous-release"
check "reinstalling the release" sh scripts/install-inoink.sh "$WORK/pkg-1.2.0.tar.gz" "$KOBO"
check "--check passes while an update waits (the start installs it)" dispatch --check
apply_update
check "reinstalling clears the mark" test ! -e "$R2/LOADFAIL"
check "reinstalling the active version keeps the previous one" test "$(cat "$B/previous-release")" = 1.1.0
check "the installer refreshes an existing menu entry" grep -q -- "--check" "$KOBO/.adds/nm/inoink"

# A package whose files do not match their manifest after unpacking is not installed.
cp -R "$WORK/stage-1.2.0" "$WORK/stage-bad"; printf '1.3.0\n' > "$WORK/stage-bad/inoink/VERSION"
echo "changed after packaging" >> "$WORK/stage-bad/inoink/release/nickel.sh"
tar -czf "$WORK/pkg-bad.tar.gz" -C "$WORK/stage-bad" inoink
check "a package with mismatched files copies" sh scripts/install-inoink.sh "$WORK/pkg-bad.tar.gz" "$KOBO"
apply_update
check "but is not installed" test "$(cat "$B/active-release")" = 1.2.0 -a ! -d "$B/releases/1.3.0"
check "and the log says which file differs" grep -q "unpacked files differ from the package: nickel.sh" "$B/data/inoink.log"

# --- launcher: Nickel is restored exactly once -------------------------------------------------
rm -f /tmp/reboot /tmp/power_off
rm -rf /tmp/inoink.lock
run_launcher() { PATH="$STUBS:$PATH" INOINK_DATA="$B/data" sh "$B/releases/1.2.0/inoink-run.sh" > /dev/null 2>&1 < /dev/null; }

rm -f "$B/data/nickel.log" "$B/data/ran.log" "$WORK/calls.log"
run_launcher; sleep 2
check "launcher ran the app" grep -q "inoink 1.2.0 ran" "$B/data/ran.log"
check "launcher stopped Nickel's processes" grep -q "killall -TERM nickel" "$WORK/calls.log"
check "Nickel restored once after a normal exit" test "$(wc -l < "$B/data/nickel.log" | tr -d " ")" = 1
check "lock released" test ! -d /tmp/inoink.lock

rm -f "$B/data/nickel.log"
FAKE_EXIT=3 run_launcher; sleep 2
check "Nickel restored once after a failing app" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1

# A second launch while one runs does nothing.
sleep 30 & HOLDER=$!
mkdir /tmp/inoink.lock; echo $HOLDER > /tmp/inoink.lock/pid
rm -f "$B/data/nickel.log" "$B/data/ran.log"
run_launcher; sleep 2
check "double launch is ignored" test ! -e "$B/data/ran.log"
check "double launch does not touch Nickel" test ! -e "$B/data/nickel.log"
kill $HOLDER 2>/dev/null; rm -rf /tmp/inoink.lock

# A lock whose process is gone does not block the launch.
mkdir /tmp/inoink.lock; echo 999999 > /tmp/inoink.lock/pid
rm -f "$B/data/ran.log"
run_launcher; sleep 2
check "stale lock is cleared and the app runs" grep -q "inoink 1.2.0 ran" "$B/data/ran.log"
check "stale lock is released afterwards" test ! -d /tmp/inoink.lock

# Reboot intent is honoured instead of restarting Nickel.
touch /tmp/reboot
rm -f "$B/data/nickel.log" "$WORK/calls.log"
run_launcher; sleep 2
check "reboot requested by the app is performed" grep -q "^reboot" "$WORK/calls.log"
check "Nickel is not restarted when rebooting" test ! -e "$B/data/nickel.log"
rm -f /tmp/reboot

# MediaTek models reboot instead of restarting Nickel (kernel crash when Nickel reloads the
# Wi-Fi drivers), unless explicitly overridden.
rm -f "$B/data/nickel.log" "$WORK/calls.log"
PLATFORM=mt8113t-ntx run_launcher; sleep 2
check "MediaTek exit reboots cleanly" grep -q "^reboot" "$WORK/calls.log"
check "MediaTek exit does not restart Nickel" test ! -e "$B/data/nickel.log"
rm -f "$B/data/nickel.log" "$WORK/calls.log"
PLATFORM=mt8113t-ntx INOINK_RESTART_NICKEL=1 run_launcher; sleep 2
check "the override restarts Nickel instead" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1

# MediaTek: Nickel restarts directly when the app reports the Wi-Fi unused and it was off at launch.
# (Assignments before a function call outlive it in some shells: clear the earlier ones.)
unset INOINK_RESTART_NICKEL PLATFORM INOINK_SYSROOT INTERFACE
mkdir -p "$WORK/nowifi" "$WORK/wifisys/sys/class/net/wlan0"; printf 'up\n' > "$WORK/wifisys/sys/class/net/wlan0/operstate"
printf '#!/bin/sh\ntouch /tmp/inoink-nickel\nexit 0\n' > "$B/releases/1.2.0/inoink"
rm -f "$B/data/nickel.log" "$WORK/calls.log"
PLATFORM=mt8113t-ntx INOINK_SYSROOT="$WORK/nowifi" run_launcher; sleep 2
check "MediaTek exit restarts Nickel when the Wi-Fi was unused" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1
check_not "MediaTek exit with the Wi-Fi unused does not reboot" grep -q "^reboot" "$WORK/calls.log"
check "the marker is consumed" test ! -e /tmp/inoink-nickel
rm -f "$B/data/nickel.log" "$WORK/calls.log"
PLATFORM=mt8113t-ntx INOINK_SYSROOT="$WORK/wifisys" INTERFACE=wlan0 run_launcher; sleep 2
check "MediaTek reboots when the Wi-Fi was on at launch" grep -q "^reboot" "$WORK/calls.log"
rm -f /tmp/inoink-nickel
printf '#!/bin/sh\nexit 0\n' > "$B/releases/1.2.0/inoink"
touch /tmp/inoink-nickel; rm -f "$B/data/nickel.log" "$WORK/calls.log"
PLATFORM=mt8113t-ntx INOINK_SYSROOT="$WORK/nowifi" run_launcher; sleep 2
check "a stale marker from an earlier run is ignored" grep -q "^reboot" "$WORK/calls.log"
rm -f /tmp/inoink-nickel
unset PLATFORM INOINK_SYSROOT INTERFACE

# Termination by signal restores Nickel too.
printf '#!/bin/sh\nsleep 30\n' > "$B/releases/1.2.0/inoink"
rm -f "$B/data/nickel.log"
PATH="$STUBS:$PATH" INOINK_DATA="$B/data" sh "$B/releases/1.2.0/inoink-run.sh" > /dev/null 2>&1 < /dev/null &
LPID=$!
sleep 1; kill -TERM $LPID; wait $LPID 2>/dev/null; sleep 1
check "SIGTERM restores Nickel once" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1
pkill -f "sleep 30" 2>/dev/null
rm -rf /tmp/inoink.lock

# --- launcher: starts with the Kobo's own light and Wi-Fi state ------------------------------------
SYS="$WORK/sys"
printf '#!/bin/sh\necho "inoink 1.2.0 ran fl=$INOINK_FL_WHITE wifi=$INOINK_WIFI" >> "$INOINK_DATA/ran.log"\nexit 0\n' > "$B/releases/1.2.0/inoink"
mkdir -p "$SYS/sys/class/backlight/mxc_msp430.0" "$SYS/sys/class/net/wlan0"
printf '[PowerOptions]\nFrontLightLevel=48\n' > "$WORK/conf"
run_state() { rm -f "$B/data/ran.log" /tmp/reboot; rm -rf /tmp/inoink.lock; PATH="$STUBS:$PATH" INOINK_SYSROOT="$SYS" INOINK_KOBO_CONF="$WORK/conf" INTERFACE=wlan0 INOINK_DATA="$B/data" sh "$B/releases/1.2.0/inoink-run.sh" > /dev/null 2>&1 < /dev/null; sleep 2; }
stubs_pidof_none() { printf '#!/bin/sh\nexit 0\n' > "$STUBS/pidof"; chmod +x "$STUBS/pidof"; }
stubs_pidof_none
echo 0 > "$SYS/sys/class/backlight/mxc_msp430.0/brightness"; echo up > "$SYS/sys/class/net/wlan0/operstate"
run_state
check "zero sysfs light falls back to the Kobo setting, Wi-Fi up" grep -q "fl=48 wifi=1" "$B/data/ran.log"
echo down > "$SYS/sys/class/net/wlan0/operstate"
run_state
check "Wi-Fi down is reported as off" grep -q "wifi=0" "$B/data/ran.log"
echo 30 > "$SYS/sys/class/backlight/mxc_msp430.0/brightness"
run_state
check "a live sysfs reading wins" grep -q "fl=30" "$B/data/ran.log"
echo 0 > "$SYS/sys/class/backlight/mxc_msp430.0/brightness"; printf 'FrontLightState=false\nFrontLightLevel=48\n' > "$WORK/conf"
run_state
check "light known to be off stays off" grep -q "fl=0 " "$B/data/ran.log"
check "launch line is logged" grep -q "^launch: light sys=0" "$B/data/inoink.log"
check "device line is logged" grep -q "^device: product=" "$B/data/inoink.log"

# --- launcher: Restart InoInk starts again through the dispatcher, without the Kobo interface ----
unset PLATFORM INOINK_SYSROOT INTERFACE
fake_restart() { # release: the first run asks for a restart, the second just exits
	printf '#!/bin/sh\necho "%s ran fl=$INOINK_FL_WHITE used=$INOINK_WIFI_USED" >> "$INOINK_DATA/ran.log"\nif [ -e "$INOINK_DATA/restarted" ]; then [ -n "${FAKE_SECOND_NICKEL:-}" ] && touch /tmp/inoink-nickel; else touch "$INOINK_DATA/restarted" /tmp/inoink-restart; [ -n "${FAKE_FIRST_NICKEL:-}" ] && touch /tmp/inoink-nickel; fi\nexit 0\n' "$1" > "$B/releases/$1/inoink"
	chmod +x "$B/releases/$1/inoink"
	sh scripts/release-manifest.sh "$B/releases/$1"
}
restart_run() { # [release]: runs that release's launcher (default: the active one)
	r=${1:-$(cat "$B/active-release")}
	rm -f "$B/data/ran.log" "$B/data/nickel.log" "$B/data/restarted" "$WORK/calls.log" /tmp/inoink-restart /tmp/inoink-nickel
	rm -rf /tmp/inoink.lock
	PATH="$STUBS:$PATH" INOINK_DATA="$B/data" sh "$B/releases/$r/inoink-run.sh" > /dev/null 2>&1 < /dev/null
	sleep 2
}
second_run() { sed -n 2p "$B/data/ran.log"; }

fake_restart 1.2.0
check "an update can wait while InoInk runs" sh scripts/install-inoink.sh "$WORK/pkg-1.1.0.tar.gz" "$KOBO"
echo 30 > "$SYS/sys/class/backlight/mxc_msp430.0/brightness"; echo down > "$SYS/sys/class/net/wlan0/operstate"
INOINK_SYSROOT="$SYS" INOINK_KOBO_CONF="$WORK/conf" INTERFACE=wlan0 restart_run 1.2.0
unset INOINK_SYSROOT INOINK_KOBO_CONF INTERFACE
check "the first run starts with the Kobo's light" grep -q "^1.2.0 ran fl=30 " "$B/data/ran.log"
check "Restart InoInk installs the waiting update and starts it" grep -q "^inoink 1.1.0 ran" "$B/data/ran.log"
check "the update is active" test "$(cat "$B/active-release")" = 1.1.0
check "the restarted app keeps its own light" grep -q "^inoink 1.1.0 ran fl= " "$B/data/ran.log"
check "the Kobo interface is restored once, after the restarted run" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1
check_not "a restart does not reboot" grep -q "^reboot" "$WORK/calls.log"
check "the log records the restart" grep -q "restarting InoInk" "$B/data/inoink.log"
check "the request is consumed" test ! -e /tmp/inoink-restart
check "lock released after the restarted run" test ! -d /tmp/inoink.lock

fake_restart 1.1.0
PLATFORM=mt8113t-ntx INOINK_SYSROOT="$WORK/nowifi" FAKE_SECOND_NICKEL=1 restart_run
unset PLATFORM INOINK_SYSROOT FAKE_SECOND_NICKEL
check "the restarted app hears an earlier run used the Wi-Fi" test "$(second_run)" = "1.1.0 ran fl= used=1"
check "MediaTek: quitting after such a restart still reboots" grep -q "^reboot" "$WORK/calls.log"
check "and does not restart Nickel" test ! -e "$B/data/nickel.log"

PLATFORM=mt8113t-ntx INOINK_SYSROOT="$WORK/nowifi" FAKE_FIRST_NICKEL=1 FAKE_SECOND_NICKEL=1 restart_run
unset PLATFORM INOINK_SYSROOT FAKE_FIRST_NICKEL FAKE_SECOND_NICKEL
check "with the Wi-Fi never used, the restarted app is told so" test "$(second_run)" = "1.1.0 ran fl= used="
check "MediaTek: quitting then restarts Nickel directly" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1
check_not "without a reboot" grep -q "^reboot" "$WORK/calls.log"

echo bogus > "$B/active-release"; echo bogus > "$B/previous-release"
restart_run 1.1.0
check "a restart that finds nothing to start reboots" grep -q "^reboot" "$WORK/calls.log"
check "and does not restart Nickel" test ! -e "$B/data/nickel.log"
check "the log says why" grep -q "restart: no release can start" "$B/data/inoink.log"
printf '1.1.0\n' > "$B/active-release"; printf '1.2.0\n' > "$B/previous-release"

printf '#!/bin/sh\ntouch /tmp/inoink-restart\nexit 3\n' > "$B/releases/1.1.0/inoink"
restart_run
check "a failing app's restart request restores the Kobo interface instead" test "$(wc -l < "$B/data/nickel.log" | tr -d ' ')" = 1
check "and clears the request" test ! -e /tmp/inoink-restart

# --- removal ---------------------------------------------------------------------------------------
check "removal succeeds" sh scripts/remove-inoink.sh "$KOBO"
check "release removed" test ! -d "$B/releases"
check "menu entry removed" test ! -e "$KOBO/.adds/nm/inoink"
check "data kept by default" test "$(cat "$B/data/inoink.db")" = "my data"
check "unrelated apps still intact" test "$(cat "$KOBO/.adds/other/file")" = keep
echo x > "$B/INSTALL.TGZ"; echo setting > "$B/data/Settings.toml"; echo X=1 > "$B/data/config.sh"
check "removal again succeeds" sh scripts/remove-inoink.sh "$KOBO" --reset-settings
check "a waiting package is removed too" test ! -e "$B/INSTALL.TGZ"
check "settings reset" test ! -e "$B/data/Settings.toml" -a ! -e "$B/data/config.sh"
check "data kept when resetting settings" test "$(cat "$B/data/inoink.db")" = "my data"
check_not "an unknown option is refused" sh scripts/remove-inoink.sh "$KOBO" --bogus
check "purge deletes data" sh scripts/remove-inoink.sh "$KOBO" --purge-data
check "data gone after purge" test ! -d "$B"

# --- a real package, when given ------------------------------------------------------------------
if [ -n "${1:-}" ]; then
	PKG=$1
	check "package lists no absolute or traversal paths" sh -c "! tar -tzf '$PKG' | grep -Eq '(^/|(^|/)\.\.(/|\$))'"
	check "package has the license and notices" sh -c "tar -tzf '$PKG' | grep -q 'LICENSE-AGPLv3' && tar -tzf '$PKG' | grep -q 'THIRD-PARTY-NOTICES' && tar -tzf '$PKG' | grep -q 'licenses/mupdf/COPYING'"
	check "entries are owned by root (numeric 0/0)" sh -c "tar -tvzf '$PKG' | awk '{ if (\$2 ~ /\\//) print \$2; else print \$3\"/\"\$4 }' | sort -u | grep -Eqx '0/0|root/root'"
	EX="$WORK/extract"; mkdir -p "$EX"; tar -xzf "$PKG" -C "$EX"
	check "no credentials in the package" sh -c "! grep -rIlE 'client_secret|refresh_token|access_token' '$EX' | grep -q ."
	check "the release manifest lists every file with its checksum" sh -c "cd '$EX/inoink/release' && test -s MANIFEST && find . -type f ! -name MANIFEST | sed 's|^\./||' | LC_ALL=C sort | xargs cksum | cmp -s - MANIFEST"
fi

echo
if [ "$FAILS" = 0 ]; then echo "package tests passed"; else echo "$FAILS package test(s) FAILED"; exit 1; fi
