#!/bin/sh
# Portable orchestration tests; no network, real builds, or display.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd -P)
WORK=$(mktemp -d)
WORK=$(CDPATH= cd -- "$WORK" && pwd -P)
controller= signal_child=
cleanup() {
 # A failed lifecycle assertion must not leave a blocked fake emulator behind.
 [ -z "$controller" ] || kill -s TERM "$controller" 2>/dev/null || :
 [ -z "$signal_child" ] || kill -s KILL "$signal_child" 2>/dev/null || :
 rm -f "$WORK-alias"
 rm -rf "$WORK"
}
trap cleanup EXIT
repo="$WORK/repo with spaces"; bin="$WORK/bin"; log="$WORK/log"
mkdir -p "$repo/scripts" "$repo/build/inputs" "$repo/mupdf_wrapper" "$bin"
cp "$ROOT/scripts/preview-macos.sh" "$repo/scripts/"
cp "$ROOT/build/inputs.lock.json" "$repo/build/"
cp "$ROOT/.gitignore" "$repo/.gitignore"
git -C "$repo" init -q
printf 'fake archive\n' > "$repo/build/inputs/mupdf-1.27.0-source.tar.gz"
printf '#!/bin/sh\necho dev\n' > "$repo/scripts/version.sh"
printf '#!/bin/sh\nmkdir -p ../target/mupdf_wrapper/Darwin; touch ../target/mupdf_wrapper/Darwin/libmupdf_wrapper.a\n' > "$repo/mupdf_wrapper/build.sh"
chmod +x "$repo/scripts/version.sh"
HOME="$WORK/home"; INOINK_DEV_DIR="$WORK/dev profile"
mkdir -p "$HOME"
REAL_GIT=$(command -v git)
export HOME INOINK_DEV_DIR TEST_LOG="$log" TEST_REPO="$repo" REAL_GIT PATH="$bin:$PATH"
cat > "$bin/git" <<'EOF'
#!/bin/sh
if [ "${FAIL_GIT_PROBE:-0}" = 1 ]; then echo 'fatal: unexpected git failure' >&2; exit 128; fi
exec "$REAL_GIT" "$@"
EOF
cat > "$bin/uname" <<'EOF'
#!/bin/sh
case $1 in -s) echo "${FAKE_OS:-Darwin}";; -m) echo "${FAKE_ARCH:-arm64}";; esac
EOF
cat > "$bin/brew" <<'EOF'
#!/bin/sh
echo "brew $*" >> "$TEST_LOG"
case $1 in
 --prefix) echo "$TEST_REPO/brew/${2:-base}";;
 list) if [ "${3:-}" = "${MISSING:-none}" ] && [ ! -e "$TEST_REPO/installed" ]; then exit 1; fi; echo "$3 1.0";;
 install) touch "$TEST_REPO/installed";;
esac
EOF
cat > "$bin/rustc" <<'EOF'
#!/bin/sh
echo 'host: aarch64-apple-darwin'
EOF
cat > "$bin/xcrun" <<'EOF'
#!/bin/sh
if [ "$1" = --find ]; then echo /usr/bin/clang; else echo fake-clang; fi
EOF
cat > "$bin/shasum" <<'EOF'
#!/bin/sh
case $3 in *mupdf-1.27.0-source.tar.gz) echo "${BAD_HASH:-ae2442416de499182d37a526c6fa2bacc7a3bed5a888d113ca04844484dfe7c6}  file";; *) echo 'script-hash  file';; esac
EOF
cat > "$bin/tar" <<'EOF'
#!/bin/sh
while [ "$#" -gt 0 ]; do if [ "$1" = -C ]; then mkdir -p "$2/build/release" "$2/include"; fi; shift; done
EOF
cat > "$bin/make" <<'EOF'
#!/bin/sh
echo "make $*" >> "$TEST_LOG"
mkdir -p build/release; touch build/release/libmupdf.a build/release/libmupdf-third.a
EOF
cat > "$bin/pkg-config" <<'EOF'
#!/bin/sh
echo fake
EOF
cat > "$bin/sysctl" <<'EOF'
#!/bin/sh
echo 2
EOF
cat > "$bin/mv" <<'EOF'
#!/bin/sh
case ${FAIL_PUBLISH:-0}:$1 in 1:*/staging.*/data) exit 7 ;; esac
if [ -n "${FAIL_MV_DEST:-}" ]; then
 for arg do [ "$arg" != "$FAIL_MV_DEST" ] || exit 7; done
fi
if [ -n "${COLLIDE_MV_DEST:-}" ]; then
 for arg do
  if [ "$arg" = "$COLLIDE_MV_DEST" ]; then mkdir -p "$arg"; echo collision > "$arg/sentinel"; fi
 done
fi
/bin/mv "$@" || exit $?
if [ -n "${CANCEL_MIGRATION_DEST:-}" ]; then
 for arg do
  if [ "$arg" = "$CANCEL_MIGRATION_DEST" ]; then kill -s TERM "$(cat "$TEST_REPO/target/macos-preview/run.lock/pid")"; fi
 done
fi
case ${CANCEL_PUBLISH:-}:$1 in
 backup:*/state/data|install:*/staging.*/data)
  kill -s TERM "$(cat "$TEST_REPO/target/macos-preview/run.lock/pid")" ;;
esac
EOF
cat > "$bin/cp" <<'EOF'
#!/bin/sh
case ${FAIL_LEGACY_COPY:-0}:$* in 1:*'/live/.'*) exit 7 ;; esac
/bin/cp "$@" || exit $?
case ${CANCEL_LEGACY_COPY:-0}:$* in
 1:*'/live/.'*) kill -s TERM "$(cat "$TEST_REPO/target/macos-preview/run.lock/pid")" ;;
esac
EOF
cat > "$bin/cargo" <<'EOF'
#!/bin/sh
echo "cargo $* target=$CARGO_TARGET_DIR flags=$CARGO_ENCODED_RUSTFLAGS" >> "$TEST_LOG"
bin="$CARGO_TARGET_DIR/aarch64-apple-darwin/debug"; mkdir -p "$bin"
cat > "$bin/inoink-cli" <<'INNER'
#!/bin/sh
echo "$*" >> "$TEST_LOG"
check_stdin() {
 [ "${CHECK_STDIN:-0}" = 1 ] || return 0
 [ -t 0 ] || exit 81
 printf 'stdin-ready %s\n' "$1"
 IFS= read -r input || exit 82
 [ "$input" = "dummy-$1" ] || exit 83
}
wait_for_term() {
 trap 'printf "term %s\n" "$$" >&3; IFS= read -r command <&4; exit 42' TERM
 printf 'ready %s\n' "$$" >&3
 while :; do IFS= read -r command <&4 || exit 92; done
}
case $1 in
 fixtures)
  [ "${FIXTURE_FAIL:-0}" = 0 ] || exit 4
  mkdir -p "$3"; echo fixture > "$3/db" ;;
 snapshot-login)
  check_stdin login
  [ "${LOGIN_WAIT:-0}" = 0 ] || wait_for_term
  if [ "${EXPECT_LOGIN_ENV:-0}" = 1 ]; then
   [ "${INOINK_CLIENT_ID:-}" = id ] && [ "${INOINK_CLIENT_SECRET:-}" = secret ] && [ "${INOINK_REDIRECT_URI:-}" = uri ] || exit 8
  fi
  [ "${LOGIN_FAIL:-0}" = 0 ] || exit 5
  mkdir -p "$3"; echo credentials > "$3/credentials.json" ;;
 snapshot)
  check_stdin snapshot
  [ "${SNAPSHOT_WAIT:-0}" = 0 ] || wait_for_term
  [ "${SNAPSHOT_FAIL:-0}" = 0 ] || exit 6
  mkdir -p "$5"; echo fresh > "$5/db"
  [ "${NO_MARKER:-0}" = 1 ] || touch "$5/preview-sandbox.json" ;;
 *) exit 99 ;;
esac
INNER
cat > "$bin/inoink-emulator" <<'INNER'
#!/bin/sh
echo "emulator $* PRODUCT=$PRODUCT MODEL_NUMBER=$MODEL_NUMBER SETTINGS=$INOINK_SETTINGS SDL=${SDL_VIDEODRIVER-unset} SECRETS=${INOINK_CLIENT_ID-unset}/${INOINK_CLIENT_SECRET-unset}/${INOINK_REDIRECT_URI-unset}" >> "$TEST_LOG"
if [ -n "${SIMULATE_CREDENTIALS:-}" ]; then
 (
  while [ "$#" -gt 0 ]; do
   case $1 in --data) printf '%s\n' "$SIMULATE_CREDENTIALS" > "$2/credentials.json"; break ;; esac
   shift
  done
 )
fi
case " $* " in *" --scripted-tour "*)
 # A tour changes its data and saves screens; the capture must use copies.
 data= shots=
 while [ "$#" -gt 0 ]; do case $1 in --data) data=$2; shift ;; --screenshots) shots=$2; shift ;; esac; shift; done
 echo touched > "$data/db"
 [ "${CAPTURE_EMPTY:-0}" = 1 ] || { mkdir -p "$shots"; echo a > "$shots/01-a.png"; echo b > "$shots/02-b.png"; }
 exit "${CHILD_EXIT:-0}" ;;
esac
lock="$TEST_REPO/target/macos-preview/run.lock"
if [ "${CHECK_STDIN:-0}" = 1 ]; then
 [ -t 0 ] || exit 81
 printf 'stdin-ready emulator\n'
 IFS= read -r input || exit 82
 [ "$input" = dummy-emulator ] || exit 83
fi
profile_lock="${INOINK_DEV_DIR}.run.lock"
case ${PROFILE_LOCK_MUTATION:-} in
 replace) mv "$profile_lock" "$profile_lock.original"; mkdir "$profile_lock"; echo "$$" > "$profile_lock/pid"; echo keep > "$profile_lock/keep" ;;
 missing-pid) rm "$profile_lock/pid"; echo keep > "$profile_lock/keep" ;;
 extra-file) echo keep > "$profile_lock/keep" ;;
esac
case ${CHILD_LOCK:-} in
 replace)
  mv "$lock" "$lock.original"
  mkdir "$lock"; echo "$$" > "$lock/pid"; echo keep > "$lock/keep"
  ;;
 missing-pid) rm "$lock/pid"; echo keep > "$lock/keep" ;;
 extra-file) echo keep > "$lock/keep" ;;
esac
if [ "${CHILD_WAIT:-0}" = 1 ]; then
 on_term() {
  trap '' TERM
  printf 'term %s\n' "$$" >&3
  # Hold shutdown open until the test has checked the child and lock.
  IFS= read -r command <&4
  [ "$command" = exit ] || exit 91
  exit 23
 }
 trap on_term TERM
 printf 'ready %s\n' "$$" >&3
 while :; do IFS= read -r command <&4 || exit 92; done
fi
exit "${CHILD_EXIT:-0}"
INNER
chmod +x "$bin/inoink-cli" "$bin/inoink-emulator"
EOF
chmod +x "$bin"/*
run() { sh "$repo/scripts/preview-macos.sh" "$@" > "$WORK/out" 2>&1; }
fail() { echo "FAIL: $*"; [ ! -f "$WORK/out" ] || tail -20 "$WORK/out"; [ ! -f "$log" ] || tail -5 "$log"; exit 1; }
run --help || fail help
grep -qi 'live' "$WORK/out" && grep -qi 'default' "$WORK/out" || fail 'help live default'
FAKE_OS=Linux run --build-only && fail 'unsupported OS' || :
unset FAKE_OS
FAKE_ARCH=x86_64 run --build-only && fail 'unsupported architecture' || :
unset FAKE_ARCH
for args in '--scale' '--scale nan' '--scale 0' '--scale 2.1' '--wat' '--reset --build-only' '--refresh' '--inoreader --refresh --build-only' '--inoreader --reset' '--live --inoreader' '--live --reset' '--reset' '--sample --live' '--live --sample' '--sample --inoreader' '--inoreader --sample' \
 '--capture --live' '--capture --build-only' '--capture --reset' '--device monza:390' '--capture --device' '--capture --device monza' '--capture --device 1x:2' '--capture --device a:b' '--capture --device a:1:2'; do
 # Intentional split of fixed test cases.
 # shellcheck disable=SC2086
 status=0; run $args || status=$?; [ "$status" = 2 ] || fail "invalid arguments: $args"
done
[ ! -e "$log" ] || fail 'invalid arguments ran commands'
BAD_HASH=bad run --build-only && fail 'checksum' || :
unset BAD_HASH
! grep -q '^make\|^cargo' "$log" || fail 'checksum allowed build'
: > "$log"
MISSING=gumbo-parser run --build-only || fail 'first build'
unset MISSING
grep -q '^brew install gumbo-parser$' "$log" || fail 'missing formula install'
! grep -q '^fixtures\|^emulator' "$log" || fail 'build-only launched'
[ ! -d "$repo/target/macos-preview/state" ] || fail 'build-only created state'
: > "$log"; run --build-only || fail 'cached build'
! grep -q '^make' "$log" || fail 'cached build rebuilt native'
grep -q '^cargo' "$log" || fail 'cached build skipped cargo'
rm "$repo/target/macos-preview/native/lib/libmupdf.a"
: > "$log"; run --build-only || fail 'missing archive rebuild'
grep -q '^make' "$log" || fail 'missing archive not rebuilt'
: > "$log"
CARGO_TARGET_DIR=/bad INOINK_SETTINGS=/bad SDL_VIDEODRIVER=dummy run --sample --scale 0.4 || fail launch
unset CARGO_TARGET_DIR INOINK_SETTINGS SDL_VIDEODRIVER
state="$repo/target/macos-preview/state"
grep -q '^fixtures ' "$log" || fail fixtures
grep -Fq "--scale 0.4 --screenshots $state/screenshots PRODUCT=monza MODEL_NUMBER=390 SETTINGS=$state/Settings.toml SDL=unset" "$log" 2>/dev/null || grep -Fq -- "--scale 0.4 --screenshots $state/screenshots PRODUCT=monza MODEL_NUMBER=390 SETTINGS=$state/Settings.toml SDL=unset" "$log" || fail isolation
! grep '^emulator' "$log" | grep -q -- '--online\|--scripted-tour' || fail offline
echo keep > "$state/Settings.toml"; echo cache > "$repo/target/macos-preview/native/keep"
: > "$log"; run --sample || fail relaunch
! grep -q '^fixtures' "$log" || fail 'regenerated fixtures'
[ "$(cat "$state/Settings.toml")" = keep ] || fail 'lost settings'
run --sample --reset || fail reset
[ ! -e "$state/Settings.toml" ] && [ -f "$repo/target/macos-preview/native/keep" ] || fail 'reset scope'
# Capture: the tour runs without a window on fresh sample data and replaces only its own screens.
echo keep > "$state/Settings.toml"; echo mine > "$state/data/db"
: > "$log"; run --capture --device spaBW:391 || fail capture
cap="$repo/target/macos-preview/captures/sample/spaBW"
[ -f "$cap/01-a.png" ] && [ -f "$cap/02-b.png" ] || fail 'capture output'
grep -q '^fixtures ' "$log" || fail 'capture fixtures'
grep '^emulator ' "$log" | grep -q -- '--scripted-tour' || fail 'capture tour'
grep '^emulator ' "$log" | grep -q 'PRODUCT=spaBW MODEL_NUMBER=391 .*SDL=dummy SECRETS=unset/unset/unset' || fail 'capture environment'
! grep '^emulator ' "$log" | grep -Fq -- "$state" || fail 'capture used preview state'
[ "$(cat "$state/Settings.toml")" = keep ] && [ "$(cat "$state/data/db")" = mine ] || fail 'capture changed preview state'
[ -z "$(find "$repo/target/macos-preview/captures" -name '.capture.*')" ] || fail 'capture left its work folder'
echo old > "$cap/99-stale.png"
CAPTURE_EMPTY=1 run --capture --device spaBW:391 && fail 'empty capture accepted' || :
unset CAPTURE_EMPTY
CHILD_EXIT=3 run --capture --device spaBW:391 && fail 'failed tour accepted' || :
unset CHILD_EXIT
[ -f "$cap/99-stale.png" ] || fail 'failed capture replaced screens'
[ -z "$(find "$repo/target/macos-preview/captures" -name '.capture.*')" ] || fail 'failed capture left its work folder'
run --capture --device spaBW:391 || fail recapture
[ ! -e "$cap/99-stale.png" ] && [ -f "$cap/01-a.png" ] || fail 'recapture kept stale screens'
run --capture || fail 'default capture'
[ -f "$repo/target/macos-preview/captures/sample/monza/01-a.png" ] && [ -f "$cap/01-a.png" ] || fail 'captures of devices are separate'
[ ! -e "$repo/target/macos-preview/run.lock" ] || fail 'capture lock cleanup'
rm -rf "$state/data"
FIXTURE_FAIL=1 run --sample && fail 'fixture failure' || :
unset FIXTURE_FAIL
[ ! -e "$state/data" ] || fail 'fixture failure left data'
CHILD_EXIT=7 run --sample && fail 'child failure' || status=$?
unset CHILD_EXIT
[ "$status" = 7 ] || fail 'child status'
lock="$repo/target/macos-preview/run.lock"
[ ! -e "$lock" ] || fail 'lock cleanup'
mkdir "$lock"; echo $$ > "$lock/pid"
run --build-only && fail 'live lock' || :
[ -d "$lock" ] || fail 'removed live lock'
[ "$(cat "$lock/pid")" = "$$" ] || fail 'changed live lock owner'
for pid in 99999999 invalid ''; do
 if [ -n "$pid" ]; then echo "$pid" > "$lock/pid"; else rm "$lock/pid"; fi
 : > "$log"
 run --build-only && fail 'stale or incomplete lock accepted' || :
 grep -q 'refusing automatic removal' "$WORK/out" || fail 'missing lock refusal'
 grep -Fq "$lock" "$WORK/out" || fail 'missing manual recovery path'
 [ -d "$lock" ] || fail 'removed stale or incomplete lock'
 if [ -n "$pid" ]; then
  [ "$(cat "$lock/pid")" = "$pid" ] || fail 'changed refused lock owner'
 else
  [ ! -e "$lock/pid" ] || fail 'created PID for incomplete lock'
 fi
 [ ! -s "$log" ] || fail 'refused lock ran build commands'
done
rm -r "$lock"
for mode in replace missing-pid extra-file; do
 CHILD_LOCK=$mode run --sample || fail "lock mutation: $mode"
 unset CHILD_LOCK
 [ "$(cat "$lock/keep")" = keep ] || fail "deleted unowned lock contents: $mode"
 case $mode in
  replace)
   [ -f "$lock/pid" ] || fail 'removed replacement owner'
   [ "$(cat "$lock/pid")" != "$(cat "$lock.original/pid")" ] || fail 'replacement test reused owner'
   rm -r "$lock.original"
   ;;
  *) [ ! -e "$lock/pid" ] || fail "left owned PID: $mode" ;;
 esac
 rm -r "$lock"
done

# Keep the launcher in the foreground: an asynchronous shell itself inherits INT
# ignored. Only its emulator should inherit that disposition. A controller uses
# FIFOs for readiness and shutdown acknowledgment, never timing-based polling.
mkfifo "$WORK/events" "$WORK/commands"
exec 3<> "$WORK/events" 4<> "$WORK/commands"
for signal in INT TERM; do
 (
  launcher=
  # Unblock shutdown even if a controller assertion fails.
  trap 'printf "exit\n" >&4' EXIT
  IFS=' ' read -r event pid <&3
  [ "$event" = ready ] || fail 'child readiness'
  echo "$pid" > "$WORK/signal-child"
  launcher=$(cat "$lock/pid")
  [ "$launcher" != "$pid" ] || fail 'launcher PID is child PID'
  kill -0 "$pid" || fail 'child not running at readiness'
  kill -s "$signal" "$launcher" || fail "send $signal"
  IFS=' ' read -r event stopped_pid <&3
  [ "$event" = term ] && [ "$stopped_pid" = "$pid" ] || fail "$signal not forwarded as TERM"
  kill -0 "$pid" || fail 'child exited before shutdown acknowledgment'
  [ "$(cat "$lock/pid")" = "$launcher" ] || fail 'lock released before child exit'
  sh "$repo/scripts/preview-macos.sh" --build-only > "$WORK/contender-out" 2>&1 && fail 'concurrent launcher accepted during shutdown'
  grep -q 'preview already running' "$WORK/contender-out" || fail 'shutdown lock not live'
 ) &
 controller=$!
 status=0; CHILD_WAIT=1 run --sample || status=$?
 unset CHILD_WAIT
 signal_child=$(cat "$WORK/signal-child")
 wait "$controller" || fail "$signal controller"
 controller=
 [ "$status" = 23 ] || fail "$signal child exit status: $status"
 ! kill -0 "$signal_child" 2>/dev/null || fail "$signal child not reaped"
 signal_child=
 [ ! -e "$lock" ] || fail "$signal lock not released after child exit"
done
exec 3>&- 4>&-

real="$repo/target/macos-preview/inoreader"
: > "$log"; run --inoreader --build-only || fail 'real build only'
[ ! -e "$real" ] || fail 'real build only created private data'
: > "$log"
LOGIN_FAIL=1 run --inoreader && fail 'login failure accepted' || :
unset LOGIN_FAIL
! grep -q '^snapshot \|^emulator ' "$log" || fail 'login failure continued'
: > "$log"
( export EXPECT_LOGIN_ENV=1 INOINK_CLIENT_ID=id INOINK_CLIENT_SECRET=secret INOINK_REDIRECT_URI=uri; run --inoreader ) || fail 'first snapshot'
[ "$(grep -c '^snapshot-login ' "$log")" = 1 ] && [ "$(grep -c '^snapshot ' "$log")" = 1 ] || fail 'first snapshot commands'
grep '^emulator ' "$log" | grep -q 'SECRETS=unset/unset/unset' || fail 'emulator inherited secrets'
! grep '^emulator ' "$log" | grep -q -- '--online\|/auth' || fail 'real emulator online or received auth path'
[ -f "$real/state/data/preview-sandbox.json" ] || fail 'snapshot marker'
[ "$(ls -ld "$real/state" | cut -c1-10)" = drwx------ ] || fail 'private state permissions'
echo local > "$real/state/data/db"; echo settings > "$real/state/Settings.toml"
rm -rf "$real/auth"
: > "$log"; run --inoreader || fail 'offline reuse without credentials'
! grep -q '^snapshot' "$log" || fail 'reuse contacted auth or network'
[ "$(cat "$real/state/data/db")" = local ] || fail 'reuse lost local changes'
run --inoreader --refresh || fail 'refresh'
[ "$(cat "$real/state/data/db")" = fresh ] && [ "$(cat "$real/state/Settings.toml")" = settings ] || fail 'refresh data/settings'
[ -f "$real/auth/credentials.json" ] && [ -f "$state/data/db" ] && [ -f "$repo/target/macos-preview/native/keep" ] || fail 'refresh isolation'
echo local > "$real/state/data/db"
for mode in SNAPSHOT_FAIL NO_MARKER FAIL_PUBLISH CANCEL_BACKUP CANCEL_INSTALL; do
 : > "$log"
 case $mode in
  SNAPSHOT_FAIL) SNAPSHOT_FAIL=1 run --inoreader --refresh && fail 'download failure accepted' || : ;;
  NO_MARKER) NO_MARKER=1 run --inoreader --refresh && fail 'missing downloaded marker accepted' || : ;;
  FAIL_PUBLISH) FAIL_PUBLISH=1 run --inoreader --refresh && fail 'publication failure accepted' || : ;;
  CANCEL_BACKUP|CANCEL_INSTALL)
   case $mode in CANCEL_BACKUP) point=backup ;; CANCEL_INSTALL) point=install ;; esac
   status=0; CANCEL_PUBLISH=$point run --inoreader --refresh || status=$?
   [ "$status" = 143 ] || fail "publication cancellation status: $status" ;;
 esac
 unset SNAPSHOT_FAIL NO_MARKER FAIL_PUBLISH CANCEL_PUBLISH
 [ "$(cat "$real/state/data/db")" = local ] || fail 'failure lost previous data'
 ! grep -q '^emulator ' "$log" || fail 'failure launched emulator'
 [ -z "$(find "$real" -name 'staging.*' -print)" ] || fail 'failure left staging'
done
rm "$real/state/data/preview-sandbox.json"
: > "$log"; run --inoreader && fail 'unmarked state accepted' || :
! grep -q '^snapshot\|^emulator' "$log" || fail 'unmarked state opened'
touch "$real/state/data/preview-sandbox.json"
run --sample --reset || fail 'sample reset with real data'
[ "$(cat "$real/state/data/db")" = local ] && [ -f "$real/auth/credentials.json" ] || fail 'sample reset removed real data'
# A capture of the snapshot works on a copy and never downloads.
: > "$log"; run --inoreader --capture || fail 'snapshot capture'
[ -f "$repo/target/macos-preview/captures/inoreader/monza/01-a.png" ] || fail 'snapshot capture output'
! grep -q '^snapshot\|^fixtures' "$log" || fail 'snapshot capture downloaded or used samples'
[ "$(cat "$real/state/data/db")" = local ] || fail 'snapshot capture changed the snapshot'

# Interrupt the downloader and verify the lock and old snapshot survive until reaped.
mkfifo "$WORK/events2" "$WORK/commands2"
exec 3<> "$WORK/events2" 4<> "$WORK/commands2"
(
 trap 'printf "exit\n" >&4' EXIT
 IFS=' ' read -r event pid <&3
 [ "$event" = ready ] || fail 'download readiness'
 echo "$pid" > "$WORK/signal-child"
 launcher=$(cat "$lock/pid")
 kill -s INT "$launcher"
 IFS=' ' read -r event stopped_pid <&3
 [ "$event" = term ] && [ "$stopped_pid" = "$pid" ] || fail 'download signal forwarding'
 [ "$(cat "$lock/pid")" = "$launcher" ] || fail 'download lock released early'
 [ "$(cat "$real/state/data/db")" = local ] || fail 'download changed old data'
) &
controller=$!
status=0; SNAPSHOT_WAIT=1 run --inoreader --refresh || status=$?
signal_child=$(cat "$WORK/signal-child")
wait "$controller" || fail 'download signal controller'; controller=
[ "$status" = 130 ] || fail "download interruption status: $status"
! kill -0 "$signal_child" 2>/dev/null || fail 'downloader not reaped'; signal_child=
[ ! -e "$lock" ] && [ -z "$(find "$real" -name 'staging.*' -print)" ] || fail 'interruption cleanup'
[ "$(cat "$real/state/data/db")" = local ] || fail 'interruption lost data'
exec 3>&- 4>&-

# Instrument only the copied launcher: hold the exact spawn-to-$! gap open.
# No production test hooks or sleeps. Builtins here leave $! unchanged.
python3 - "$repo/scripts/preview-macos.sh" "$repo/scripts/preview-gap.sh" <<'PY'
import pathlib
import sys
source = pathlib.Path(sys.argv[1]).read_text()
needle = ' child=$!\n'
assert source.count(needle) == 1
hook = ''' if [ "${STARTUP_GAP:-0}" = 1 ]; then
  printf 'gap\\n' >&3
  while [ "$interrupted" = 0 ]; do IFS= read -r command <&5 || :; done
 fi
'''
pathlib.Path(sys.argv[2]).write_text(source.replace(needle, hook + needle))
PY
mkfifo "$WORK/gap-events" "$WORK/gap-commands" "$WORK/gap-release"
exec 3<> "$WORK/gap-events" 4<> "$WORK/gap-commands" 5<> "$WORK/gap-release"
for mode in login snapshot emulator; do
 for signal in INT TERM; do
  case $mode in
   login) rm -rf "$real/auth"; args='--inoreader --refresh'; LOGIN_WAIT=1; export LOGIN_WAIT ;;
   snapshot) mkdir -p "$real/auth"; touch "$real/auth/credentials.json"; args='--inoreader --refresh'; SNAPSHOT_WAIT=1; export SNAPSHOT_WAIT ;;
   emulator) args=--sample; CHILD_WAIT=1; export CHILD_WAIT ;;
  esac
  (
   trap 'printf "exit\n" >&4' EXIT
   ready=0 gap=0 pid=
   while [ "$ready:$gap" != 1:1 ]; do
    IFS=' ' read -r event value <&3
    case $event in
     ready) ready=1; pid=$value ;;
     gap) gap=1 ;;
     *) fail "unexpected startup event: $event" ;;
    esac
   done
   echo "$pid" > "$WORK/signal-child"
   launcher=$(cat "$lock/pid")
   kill -s "$signal" "$launcher" || fail 'startup signal'
   # Release read even on shells that restart it after running a trap.
   printf 'continue\n' >&5
   IFS=' ' read -r event stopped_pid <&3
   [ "$event" = term ] && [ "$stopped_pid" = "$pid" ] || fail 'startup gap did not forward TERM'
   kill -0 "$pid" || fail 'startup child not held for reaping'
   [ "$(cat "$lock/pid")" = "$launcher" ] || fail 'startup lock released early'
   [ "$(cat "$real/state/data/db")" = local ] || fail 'startup changed old snapshot'
   sh "$repo/scripts/preview-macos.sh" --build-only > "$WORK/contender-out" 2>&1 && fail 'startup gap allowed concurrent launch'
   grep -q 'preview already running' "$WORK/contender-out" || fail 'startup lock not live'
  ) &
  controller=$!
  status=0
  # Intentional split of fixed arguments.
  # shellcheck disable=SC2086
  STARTUP_GAP=1 sh "$repo/scripts/preview-gap.sh" $args > "$WORK/out" 2>&1 || status=$?
  signal_child=$(cat "$WORK/signal-child")
  wait "$controller" || fail "startup controller: $mode $signal"; controller=
  case $mode:$signal in emulator:*) expected=23 ;; *:INT) expected=130 ;; *:TERM) expected=143 ;; esac
  [ "$status" = "$expected" ] || fail "startup status: $mode $signal $status"
  ! kill -0 "$signal_child" 2>/dev/null || fail 'startup child not reaped'; signal_child=
  [ ! -e "$lock" ] || fail 'startup lock not cleaned'
  [ -z "$(find "$real" -name 'staging.*' -print)" ] || fail 'startup staging not cleaned'
  unset LOGIN_WAIT SNAPSHOT_WAIT CHILD_WAIT
 done
done
exec 3>&- 4>&- 5>&-

# Exercise a real terminal stdin, including first-use login, downloader, and
# emulator, then the ordinary sample path. Only fixed dummy input is sent.
python3 - "$repo" <<'PY'
import errno
import os
import pathlib
import pty
import select
import signal
import sys
import time

repo = pathlib.Path(sys.argv[1])
real = repo / 'target/macos-preview/inoreader'
(real / 'auth/credentials.json').unlink(missing_ok=True)
for args, expected in [(['--inoreader', '--refresh'], ['login', 'snapshot', 'emulator']),
                       (['--sample'], ['emulator'])]:
    pid, terminal = pty.fork()
    if pid == 0:
        os.environ['CHECK_STDIN'] = '1'
        os.execvp('sh', ['sh', str(repo / 'scripts/preview-macos.sh'), *args])
    transcript = b''
    pending = list(expected)
    deadline = time.monotonic() + 30
    reaped = False
    try:
        while True:
            remaining = deadline - time.monotonic()
            assert remaining > 0, f'PTY timeout: {transcript!r}'
            readable, _, _ = select.select([terminal], [], [], remaining)
            assert readable, f'PTY timeout: {transcript!r}'
            try:
                data = os.read(terminal, 65536)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                data = b''
            if not data:
                break
            transcript += data
            if pending and f'stdin-ready {pending[0]}\r\n'.encode() in transcript:
                stage = pending.pop(0)
                os.write(terminal, f'dummy-{stage}\n'.encode())
        _, status = os.waitpid(pid, 0)
        reaped = True
        assert os.waitstatus_to_exitcode(status) == 0, transcript.decode(errors='replace')
        assert not pending, f'missing stdin probes: {pending}; {transcript!r}'
        assert not (repo / 'target/macos-preview/run.lock').exists()
    finally:
        if not reaped:
            os.killpg(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        os.close(terminal)
PY
# Persistent live profile: only dummy data, with no terminal authorization.
: > "$log"
( export INOINK_CLIENT_ID=id INOINK_CLIENT_SECRET=secret INOINK_REDIRECT_URI=uri; run < /dev/null ) || fail 'default live launch'
grep -Fq "Live dev profile: $INOINK_DEV_DIR" "$WORK/out" || fail 'live profile announcement'
grep -Fq 'Changes sync to your real Inoreader account.' "$WORK/out" || fail 'live warning'
grep -Fq 'Settings > Accounts > Set up from a phone...' "$WORK/out" || fail 'first sign-in guidance'
grep '^emulator ' "$log" | grep -Fq -- "--data $INOINK_DEV_DIR/data" || fail 'live data path'
grep '^emulator ' "$log" | grep -Fq -- "--screenshots $INOINK_DEV_DIR/screenshots" || fail 'live screenshots path'
grep '^emulator ' "$log" | grep -Fq "SETTINGS=$INOINK_DEV_DIR/Settings.toml" || fail 'live settings path'
grep '^emulator ' "$log" | grep -q -- '--online' || fail 'live not online'
grep '^emulator ' "$log" | grep -q 'SECRETS=unset/unset/unset' || fail 'live inherited secrets'
! grep -q '^authorize\|^snapshot\|^fixtures' "$log" || fail 'live invoked CLI'
[ "$(ls -ld "$INOINK_DEV_DIR" | cut -c1-10)" = drwx------ ] && [ "$(ls -ld "$INOINK_DEV_DIR/data" | cut -c1-10)" = drwx------ ] || fail 'live permissions'
printf 'settings\n' > "$INOINK_DEV_DIR/Settings.toml"
printf 'database\n' > "$INOINK_DEV_DIR/data/db"
SIMULATE_CREDENTIALS=dummy-token run --live < /dev/null || fail 'simulated sign-in'
unset SIMULATE_CREDENTIALS
: > "$log"; run < /dev/null || fail 'signed-in relaunch'
[ "$(cat "$INOINK_DEV_DIR/data/credentials.json")" = dummy-token ] && [ "$(cat "$INOINK_DEV_DIR/Settings.toml")" = settings ] || fail 'live persistence'
! grep -q '^authorize\|^snapshot\|^fixtures' "$log" || fail 'relaunch invoked CLI'
! grep -Fq 'Settings > Accounts > Set up from a phone...' "$WORK/out" || fail 'signed-in setup guidance repeated'
run --live --live || fail 'repeated live mode'
run --sample --sample || fail 'repeated sample mode'
run --inoreader --inoreader || fail 'repeated snapshot mode'
SIMULATE_CREDENTIALS=rotated-token run || fail 'simulated refresh'
unset SIMULATE_CREDENTIALS
run || fail 'rotated token relaunch'
[ "$(cat "$INOINK_DEV_DIR/data/credentials.json")" = rotated-token ] || fail 'rotated token lost'
rm "$INOINK_DEV_DIR/data/credentials.json"
: > "$log"; run < /dev/null || fail 'signed-out launch'
[ ! -e "$INOINK_DEV_DIR/data/credentials.json" ] && grep -Fq 'Settings > Accounts > Set up from a phone...' "$WORK/out" || fail 'signed-out guidance'
! grep -q '^authorize\|^snapshot\|^fixtures' "$log" || fail 'signed-out auto authorization'
printf 'rotated-token\n' > "$INOINK_DEV_DIR/data/credentials.json"
# Compare the entire profile, including names and bytes, around unrelated modes.
profile_digest() { (cd "$INOINK_DEV_DIR" && find . -type f -exec /usr/bin/shasum -a 256 {} \; | sort); }
profile_digest > "$WORK/profile-before"
run --sample --reset || fail 'sample reset isolation'
run --inoreader --refresh || fail 'snapshot refresh isolation'
run --capture --sample || fail 'sample capture isolation'
run --capture --inoreader || fail 'snapshot capture isolation'
run --build-only --live || fail 'live build-only isolation'
profile_digest > "$WORK/profile-after"
cmp -s "$WORK/profile-before" "$WORK/profile-after" || fail 'other mode changed live files'
# A clean build output cannot remove persistent state.
rm -rf "$repo/target"
: > "$log"; run || fail 'launch after cargo clean'
cmp -s "$WORK/profile-before" "$WORK/profile-after" || fail 'profile comparison'
profile_digest > "$WORK/profile-after"
cmp -s "$WORK/profile-before" "$WORK/profile-after" || fail 'cargo clean changed profile'
! grep -q '^authorize\|^snapshot\|^fixtures' "$log" || fail 'clean launch reauthenticated'
repo2="$WORK/second checkout"
mkdir -p "$repo2/scripts" "$repo2/build/inputs" "$repo2/mupdf_wrapper"
cp "$repo/scripts/preview-macos.sh" "$repo/scripts/version.sh" "$repo2/scripts/"
cp "$repo/build/inputs.lock.json" "$repo2/build/"
cp "$repo/build/inputs/mupdf-1.27.0-source.tar.gz" "$repo2/build/inputs/"
cp "$repo/mupdf_wrapper/build.sh" "$repo2/mupdf_wrapper/"
run2() { TEST_REPO="$repo2" sh "$repo2/scripts/preview-macos.sh" "$@" > "$WORK/out" 2>&1; }
: > "$log"; run2 || fail 'second checkout launch'
grep '^emulator ' "$log" | grep -Fq -- "--data $INOINK_DEV_DIR/data" || fail 'checkout profile mismatch'
! grep -q '^authorize\|^snapshot\|^fixtures' "$log" || fail 'second checkout reauthenticated'
profile_digest > "$WORK/profile-after"; cmp -s "$WORK/profile-before" "$WORK/profile-after" || fail 'second checkout changed profile'
( unset INOINK_DEV_DIR; run ) || fail 'default project profile'
[ -d "$repo/.dev/simulator/data" ] || fail 'default project profile missing'
( INOINK_DEV_DIR="$repo/.dev/simulator" run ) || fail 'explicit reserved profile'
# Fail closed if the root ignore rule is removed or negated.
cp "$repo/.gitignore" "$WORK/gitignore.saved"
printf '!/.dev/\n' >> "$repo/.gitignore"
: > "$log"; status=0; ( unset INOINK_DEV_DIR; run ) || status=$?
[ "$status" = 2 ] && [ ! -s "$log" ] || fail 'unignored local credentials accepted'
cp "$WORK/gitignore.saved" "$repo/.gitignore"
mv "$repo/.dev" "$WORK/local-profile"
ln -s "$WORK/local-profile" "$repo/.dev"
: > "$log"; status=0; ( unset INOINK_DEV_DIR; run ) || status=$?
[ "$status" = 2 ] && [ ! -s "$log" ] || fail 'symlinked .dev accepted'
rm "$repo/.dev"; mv "$WORK/local-profile" "$repo/.dev"
for bad in relative '~/literal' / '////'; do
 : > "$log"
 status=0; ( INOINK_DEV_DIR="$bad" run ) || status=$?
 [ "$status" = 2 ] || fail "invalid profile path: $bad ($status)"
 [ ! -s "$log" ] || fail 'invalid path ran build commands'
done
( INOINK_DEV_DIR=relative run --sample ) || fail 'sample validated live path'
( INOINK_DEV_DIR=relative run --build-only ) || fail 'build-only validated live path'
ln -s "$INOINK_DEV_DIR" "$WORK/profile-link"
status=0; ( INOINK_DEV_DIR="$WORK/profile-link" run ) || status=$?
[ "$status" = 2 ] || fail 'symlink profile accepted'
mkdir -p "$WORK/sandbox/data"; touch "$WORK/sandbox/data/preview-sandbox.json"
( INOINK_DEV_DIR="$WORK/sandbox" run ) && fail 'sandbox live override accepted' || :
[ -f "$WORK/sandbox/data/preview-sandbox.json" ] || fail 'sandbox marker removed'
# Build-only must not initialize its parent or migrate a legacy profile.
legacy="$repo/target/macos-preview/live"
mkdir -p "$legacy/data"; echo legacy > "$legacy/data/db"
( INOINK_DEV_DIR="$WORK/uninitialized/parent/profile" run --build-only --live ) || fail 'uninitialized build-only'
[ ! -e "$WORK/uninitialized" ] && [ -f "$legacy/data/db" ] || fail 'build-only initialized or migrated'
# Migration publishes once and retains its source as an archive.
echo credentials > "$legacy/data/credentials.json"; echo legacy-settings > "$legacy/Settings.toml"
mkdir -p "$legacy/screenshots"; echo screenshot > "$legacy/screenshots/one.png"
migrated="$WORK/migration/profile"
: > "$log"; ( INOINK_DEV_DIR="$migrated" run ) || fail 'legacy migration'
[ "$(cat "$migrated/data/db")" = legacy ] && [ "$(cat "$migrated/data/credentials.json")" = credentials ] && [ "$(cat "$migrated/Settings.toml")" = legacy-settings ] && [ -f "$migrated/screenshots/one.png" ] || fail 'migration contents'
[ -f "$legacy.migrated/data/db" ] && [ ! -e "$legacy" ] || fail 'migration archive'
! grep -q '^authorize\|^snapshot\|^fixtures' "$log" || fail 'migration invoked auth'
mkdir -p "$legacy/data"; echo newer > "$legacy/data/db"
( INOINK_DEV_DIR="$migrated" run ) || fail 'existing durable profile'
[ "$(cat "$migrated/data/db")" = legacy ] && [ "$(cat "$legacy/data/db")" = newer ] || fail 'merged existing profile'
rm -rf "$legacy" "$legacy.migrated"
# Reject dangerous sources and injected copy/publication failures without data loss.
for problem in root-link data-link marker backup copy publish cancel-copy; do
 rm -rf "$legacy" "$legacy.migrated" "$WORK/migration-failure"
 mkdir -p "$legacy/data"; echo source > "$legacy/data/db"
 case $problem in
  root-link) mv "$legacy" "$legacy.source"; ln -s "$legacy.source" "$legacy" ;;
  data-link) mv "$legacy/data" "$legacy/source-data"; ln -s source-data "$legacy/data" ;;
  marker) touch "$legacy/data/preview-sandbox.json" ;;
  backup) mkdir "$legacy.migrated"; echo backup > "$legacy.migrated/keep" ;;
 esac
 dest="$WORK/migration-failure/profile"
 case $problem in
  copy) ( FAIL_LEGACY_COPY=1 INOINK_DEV_DIR="$dest" run ) && fail 'migration copy failure accepted' || : ;;
  publish) ( FAIL_MV_DEST="$dest" INOINK_DEV_DIR="$dest" run ) && fail 'migration publication failure accepted' || : ;;
  cancel-copy) status=0; ( CANCEL_LEGACY_COPY=1 INOINK_DEV_DIR="$dest" run ) || status=$?; [ "$status" = 143 ] || fail 'migration copy cancellation status' ;;
  *) ( INOINK_DEV_DIR="$dest" run ) && fail "migration accepted $problem" || : ;;
 esac
 [ -e "$legacy/data/db" ] && [ ! -e "$dest" ] || fail "migration failure lost source or published: $problem"
 [ "$problem" != backup ] || [ -f "$legacy.migrated/keep" ] || fail 'backup overwritten'
 [ -z "$(find "$WORK/migration-failure" -type d -name '.inoink-migration.*' -print 2>/dev/null)" ] || fail 'migration staging left behind'
 rm -rf "$legacy.source"
done
rm -rf "$legacy" "$legacy.migrated"
for problem in archive cancel-published; do
 rm -rf "$WORK/migration-published" "$legacy" "$legacy.migrated"
 mkdir -p "$legacy/data"; echo source > "$legacy/data/db"
 dest="$WORK/migration-published/profile"
 case $problem in
  archive) ( FAIL_MV_DEST="$legacy.migrated" INOINK_DEV_DIR="$dest" run ) && fail 'archive failure accepted' || : ;;
  cancel-published) status=0; ( CANCEL_MIGRATION_DEST="$dest" INOINK_DEV_DIR="$dest" run ) || status=$?; [ "$status" = 143 ] || fail 'published cancellation status' ;;
 esac
 [ -f "$legacy/data/db" ] && [ -f "$dest/data/db" ] || fail "published migration lost copies: $problem"
 grep -Fq "$legacy" "$WORK/out" && grep -Fq "$dest" "$WORK/out" || fail 'published migration paths not reported'
 ( INOINK_DEV_DIR="$dest" run ) || fail 'published profile reuse'
 [ -f "$legacy/data/db" ] && [ ! -e "$legacy.migrated" ] || fail 'published migration retried'
done
rm -rf "$legacy" "$legacy.migrated"
# Protect replaced, incomplete and nonempty shared profile locks.
profile_lock="$INOINK_DEV_DIR.run.lock"
for mutation in replace missing-pid extra-file; do
 ( PROFILE_LOCK_MUTATION=$mutation run ) || fail "profile lock mutation: $mutation"
 [ "$(cat "$profile_lock/keep")" = keep ] || fail "profile lock removed: $mutation"
 case $mutation in
  replace) [ -f "$profile_lock/pid" ] || fail 'replacement PID removed'; rm -r "$profile_lock.original" ;;
  *) [ ! -e "$profile_lock/pid" ] || fail 'owned profile PID left' ;;
 esac
 rm -r "$profile_lock"
done
for pid in 99999999 invalid ''; do
 mkdir "$profile_lock"; [ -z "$pid" ] || echo "$pid" > "$profile_lock/pid"
 run2 && fail 'stale profile lock accepted' || :
 grep -Fq "$profile_lock" "$WORK/out" || fail 'profile lock conflict path missing'
 [ -d "$profile_lock" ] || fail 'stale profile lock removed'
 rm -r "$profile_lock"
done
# Physical ancestor aliases must contend for the same shared profile lock.
ln -s "$WORK" "$WORK-alias"
: > "$log"
( INOINK_DEV_DIR="$WORK-alias/dev profile" run2 ) || fail 'ancestor alias launch'
grep -Fq "Live dev profile: $INOINK_DEV_DIR" "$WORK/out" || fail 'alias profile not canonical'
grep '^emulator ' "$log" | grep -Fq -- "--data $INOINK_DEV_DIR/data" || fail 'alias emulator path not canonical'
# The second checkout must fail promptly while a live child is shutting down.
mkfifo "$WORK/live-events" "$WORK/live-commands"
exec 3<> "$WORK/live-events" 4<> "$WORK/live-commands"
(
 trap 'printf "exit\n" >&4' EXIT
 IFS=' ' read -r event pid <&3; [ "$event" = ready ] || fail 'live readiness'
 echo "$pid" > "$WORK/signal-child"
 launcher=$(cat "$lock/pid")
 [ "$(cat "$profile_lock/pid")" = "$launcher" ] || fail 'live profile lock owner'
 run2 && fail 'concurrent shared profile accepted' || :
 grep -Fq "$profile_lock" "$WORK/out" || fail 'shared conflict path'
 ( INOINK_DEV_DIR="$WORK-alias/dev profile" run2 ) && fail 'ancestor alias bypassed shared lock' || :
 grep -Fq "$profile_lock" "$WORK/out" || fail 'alias conflict did not report canonical lock'
 kill -s TERM "$launcher"
 IFS=' ' read -r event stopped_pid <&3
 [ "$event" = term ] && [ "$stopped_pid" = "$pid" ] || fail 'live signal forwarding'
 [ "$(cat "$lock/pid")" = "$launcher" ] && [ "$(cat "$profile_lock/pid")" = "$launcher" ] || fail 'live locks released before reap'
) &
controller=$!
status=0; CHILD_WAIT=1 run || status=$?
signal_child=$(cat "$WORK/signal-child")
wait "$controller" || fail 'live signal controller'; controller=
[ "$status" = 23 ] || fail "live child status: $status"
! kill -0 "$signal_child" 2>/dev/null || fail 'live child not reaped'; signal_child=
[ ! -e "$lock" ] && [ ! -e "$profile_lock" ] || fail 'live locks not released'
exec 3>&- 4>&-
rm "$WORK-alias"

# Canonical identity rejects lexical aliases and profiles in or above checkouts,
# including an unrelated real Git worktree, before building or creating paths.
mkdir -p "$WORK/git-origin" "$WORK/git-worktree"
git -C "$WORK/git-origin" init -q
git -C "$WORK/git-origin" -c user.name=Test -c user.email=test@example.invalid commit -q --allow-empty -m initial
rmdir "$WORK/git-worktree"
git -C "$WORK/git-origin" worktree add -q "$WORK/git-worktree" -b preview-test
for bad in "$WORK/./profile" "$WORK/../profile" "$WORK//profile" "$repo/profile" "$repo/.dev/other" "$repo/.dev/simulator/nested" "$repo" "$WORK" "$WORK/git-worktree/nested/profile"; do
 : > "$log"
 status=0; ( INOINK_DEV_DIR="$bad" run ) || status=$?
 [ "$status" = 2 ] || fail "unsafe canonical profile accepted: $bad ($status)"
 [ ! -s "$log" ] || fail "unsafe profile ran build commands: $bad"
 [ ! -e "$WORK/git-worktree/nested" ] || fail 'validation created worktree directories'
done

# A linked data directory must never be followed, chmodded, or opened.
mkdir -p "$WORK/data-link-profile" "$WORK/data-link-target"
printf 'dummy credential\n' > "$WORK/data-link-target/credentials.json"
chmod 755 "$WORK/data-link-target"
ln -s "$WORK/data-link-target" "$WORK/data-link-profile/data"
: > "$log"
( INOINK_DEV_DIR="$WORK/data-link-profile" run ) && fail 'live data symlink accepted' || :
[ "$(ls -ld "$WORK/data-link-target" | cut -c1-10)" = drwxr-xr-x ] || fail 'data symlink target permissions changed'
[ "$(cat "$WORK/data-link-target/credentials.json")" = 'dummy credential' ] || fail 'data symlink target changed'
! grep -q '^emulator ' "$log" || fail 'data symlink launched emulator'

# Refuse to open or replace live-looking sample and snapshot directories.
# Keep byte checks independent of diagnostic wording and of the snapshot auth.
for kind in marker credentials credential-link; do
 rm -rf "$state"
 mkdir -p "$state/data"
 printf 'sample sentinel\n' > "$state/data/db"
 case $kind in
  marker) printf 'marker\n' > "$state/.inoink-dev-profile" ;;
  credentials) printf 'dummy credential\n' > "$state/data/credentials.json" ;;
  credential-link) ln -s "$WORK/data-link-target/credentials.json" "$state/data/credentials.json" ;;
 esac
 for args in '--sample' '--sample --reset'; do
  : > "$log"
  # Intentional split of fixed test cases.
  # shellcheck disable=SC2086
  run $args && fail "sample accepted $kind: $args" || :
  [ "$(cat "$state/data/db")" = 'sample sentinel' ] || fail "sample changed $kind data"
  case $kind in
   marker) [ "$(cat "$state/.inoink-dev-profile")" = marker ] || fail 'sample marker changed' ;;
   credentials) [ "$(cat "$state/data/credentials.json")" = 'dummy credential' ] || fail 'sample credentials changed' ;;
   credential-link) [ -L "$state/data/credentials.json" ] && [ "$(cat "$WORK/data-link-target/credentials.json")" = 'dummy credential' ] || fail 'sample credential link changed' ;;
  esac
  ! grep -q '^fixtures\|^emulator ' "$log" || fail 'guarded sample opened'
 done
done
for kind in marker credentials credential-link; do
 rm -rf "$real/state"
 mkdir -p "$real/state/data"
 printf 'snapshot sentinel\n' > "$real/state/data/db"
 touch "$real/state/data/preview-sandbox.json"
 case $kind in
  marker) printf 'marker\n' > "$real/state/.inoink-dev-profile" ;;
  credentials) printf 'dummy credential\n' > "$real/state/data/credentials.json" ;;
  credential-link) ln -s "$WORK/data-link-target/credentials.json" "$real/state/data/credentials.json" ;;
 esac
 : > "$log"
 run --inoreader --refresh && fail "snapshot refresh accepted $kind" || :
 [ "$(cat "$real/state/data/db")" = 'snapshot sentinel' ] || fail "snapshot refresh changed $kind data"
 case $kind in
  marker) [ "$(cat "$real/state/.inoink-dev-profile")" = marker ] || fail 'snapshot marker changed' ;;
  credentials) [ "$(cat "$real/state/data/credentials.json")" = 'dummy credential' ] || fail 'snapshot credentials changed' ;;
  credential-link) [ -L "$real/state/data/credentials.json" ] && [ "$(cat "$WORK/data-link-target/credentials.json")" = 'dummy credential' ] || fail 'snapshot credential link changed' ;;
 esac
 ! grep -q '^emulator ' "$log" || fail 'guarded snapshot opened'
done
[ -f "$INOINK_DEV_DIR/.inoink-dev-profile" ] || fail 'live profile marker missing'

# Git discovery must ignore hostile inherited repository and configuration state.
for hostile in GIT_DIR GIT_WORK_TREE GIT_CEILING_DIRECTORIES; do
 : > "$log"
 status=0
 ( export "$hostile=$WORK/nonexistent"; INOINK_DEV_DIR="$WORK/git-worktree/hidden/profile" run ) || status=$?
 [ "$status" = 2 ] || fail "hostile $hostile bypassed worktree guard: $status"
 [ ! -e "$WORK/git-worktree/hidden" ] && [ ! -s "$log" ] || fail "hostile $hostile caused side effects"
done
: > "$log"
status=0; ( FAIL_GIT_PROBE=1 INOINK_DEV_DIR="$WORK/git-probe-failure/profile" run ) || status=$?
[ "$status" = 2 ] || fail "unexpected git failure accepted: $status"
[ ! -e "$WORK/git-probe-failure" ] && [ ! -s "$log" ] || fail 'git probe failure caused side effects'

# Only exercise case aliases when this filesystem actually resolves them.
case_repo="$WORK/REPO WITH SPACES"
if [ "$case_repo" != "$repo" ] && [ -d "$case_repo" ] && [ "$case_repo" -ef "$repo" ]; then
 for bad in "$case_repo/new/profile" "$WORK/REPO WITH SPACES"; do
  : > "$log"; status=0; ( INOINK_DEV_DIR="$bad" run ) || status=$?
  [ "$status" = 2 ] && [ ! -s "$log" ] || fail "case alias accepted: $bad"
 done
 [ ! -e "$repo/new" ] || fail 'case alias created directories'
else
 echo 'case-insensitive filesystem alias test skipped'
fi

for bad in "$WORK/reserved.run.lock" "$WORK/reserved.run.lock/nested/profile"; do
 : > "$log"; status=0; ( INOINK_DEV_DIR="$bad" run ) || status=$?
 [ "$status" = 2 ] && [ ! -s "$log" ] || fail "reserved lock path accepted: $bad"
 [ ! -e "$WORK/reserved.run.lock" ] || fail 'reserved path created'
done
for kind in marker credentials credential-link; do
 mkdir -p "$profile_lock/data"
 case $kind in
  marker) printf 'marker\n' > "$profile_lock/.inoink-dev-profile" ;;
  credentials) printf 'dummy credential\n' > "$profile_lock/data/credentials.json" ;;
  credential-link) ln -s "$WORK/data-link-target/credentials.json" "$profile_lock/data/credentials.json" ;;
 esac
 run && fail "profile-containing lock accepted: $kind" || :
 grep -iq 'live profile data' "$WORK/out" && grep -iq 'not safe to delete' "$WORK/out" || fail 'missing unsafe lock warning'
 ! grep -iq 'remove.*lock\|delete.*lock' "$WORK/out" || fail 'unsafe lock deletion advice'
 [ -d "$profile_lock" ] || fail 'profile-containing lock removed'
 case $kind in
  marker) [ "$(cat "$profile_lock/.inoink-dev-profile")" = marker ] || fail 'lock marker changed' ;;
  credentials) [ "$(cat "$profile_lock/data/credentials.json")" = 'dummy credential' ] || fail 'lock credentials changed' ;;
  credential-link) [ -L "$profile_lock/data/credentials.json" ] && [ "$(cat "$WORK/data-link-target/credentials.json")" = 'dummy credential' ] || fail 'lock credential link changed' ;;
 esac
 rm -rf "$profile_lock"
done

# A destination appearing at mv time must never be silently adopted or cleaned.
for collision in publish archive; do
 rm -rf "$legacy" "$legacy.migrated" "$WORK/collision-$collision"
 mkdir -p "$legacy/data"; printf 'source\n' > "$legacy/data/db"
 dest="$WORK/collision-$collision/profile"
 case $collision in publish) collision_dest=$dest ;; archive) collision_dest=$legacy.migrated ;; esac
 : > "$log"
 ( COLLIDE_MV_DEST="$collision_dest" INOINK_DEV_DIR="$dest" run ) && fail "$collision collision accepted" || :
 [ "$(cat "$collision_dest/sentinel")" = collision ] || fail "$collision collision destination changed"
 ! grep -q '^emulator ' "$log" || fail "$collision collision launched emulator"
 grep -Fq "$collision_dest" "$WORK/out" || fail "$collision collision location not reported"
 case $collision in
  publish)
   [ "$(cat "$legacy/data/db")" = source ] || fail 'publication collision lost source'
   find "$dest" -name db -type f | grep -q . || fail 'publication collision lost copied data'
   [ ! -e "$legacy.migrated" ] || fail 'publication collision archived source' ;;
  archive)
   [ "$(cat "$dest/data/db")" = source ] || fail 'archive collision lost published profile'
   find "$legacy.migrated" -name db -type f | grep -q . || fail 'archive collision lost legacy source' ;;
 esac
done
rm -rf "$legacy" "$legacy.migrated"
echo 'preview-macos tests passed'
