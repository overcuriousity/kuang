#!/bin/sh
# Runs install.sh for the system against a fake root and a fake systemctl, and interrupts it at every
# command that changes something. Whatever the point, no temporary file may stay, and the next run must
# finish the install.
set -eu

here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d /var/tmp/kuang-test.XXXXXX)
trap 'rm -rf "$work"' EXIT
root=$work/root
key=sk-test-key

fail() { echo "FAILED: $*" >&2; [ ! -f "$work/out" ] || cat "$work/out" >&2; exit 1; }

# Only the paths of the system are moved; everything else is the script as it ships.
# /var goes first because $root lies in it.
sed -e "s|@APP@|kuang|g; s|@VERSION@|0|g; s|@REPO@|o/k|g" \
  -e "s#/var/\(tmp\|lib\|backups\)#$root/var/\1#g; s#/etc/\([\$s]\)#$root/etc/\1#g; s#/usr/local#$root/usr/local#g; s#/sys/kernel#$root/sys/kernel#g" \
  "$here/install.sh" >"$work/install.sh"
# A path that is missed would let this test change the machine it runs on.
if sed "s#$root/[a-z]*##g" "$work/install.sh" | grep -v '^ *#' | grep -nE '/(etc|var|usr|sys|opt|run|root|home)/' | grep -v 'file:///run/credentials/'; then
  fail "these paths are not in the fake root"
fi

make_bundle() {
  dir=$work/b/kuang-$1
  rm -rf "$work/b"
  mkdir -p "$dir"
  printf '#!/bin/sh\ncase "$*" in\n  --version) echo "kuang %s" ;;\n  *check-config) [ ! -e "%s" ] || echo "Warning: look here"; echo bind=127.0.0.1:8080; echo public_url=http://localhost:8080 ;;\nesac\n' "$1" "$work/warns" >"$dir/kuang"
  chmod 755 "$dir/kuang"
  echo kuang >"$dir/name"
  cp "$here/deploy/kuang.service" "$here/config.example.toml" "$dir/"
  echo "# from $1" >>"$dir/kuang.service"
  (cd "$dir" && sha256sum -- * >"$work/sums" && mv "$work/sums" SHA256SUMS)
  tar -C "$work/b" -czf "$work/$1.tar.gz" "kuang-$1"
}

mkdir "$work/bin"
real=$PATH
for name in cp install mkdir mv rm systemctl sha256sum tar; do
  cat >"$work/bin/$name" <<E2
#!/bin/sh
echo x >>"$work/count"
if [ "\$(wc -l <"$work/count")" = "\$STOP_AT" ]; then
  # At its start or after its work, so that both sides of every step are tried.
  [ "\$STOP_WHEN" = after ] || kill -\$STOP_BY "\$(cat "$work/pid")"
  interrupted=1
fi
PATH=$real
if [ $name = systemctl ]; then
  case "\$1" in
    enable|start|restart)
      [ "\$1" != enable ] || : >"$work/enabled"
      if [ "\$1 \$2" != "enable kuang" ]; then
        # Each version leaves its mark in the data, as a migration does.
        [ -e "$work/dies-early" ] || { mkdir -p "$root/var/lib/private/kuang"; "$root/usr/local/bin/kuang" --version >>"$root/var/lib/private/kuang/kuang.sqlite"; }
        [ ! -e "$work/dies-early" ] && [ ! -e "$work/dies-late" ] && : >"$work/active"
      fi ;;
    stop) rm -f "$work/active" ;;
    is-enabled) [ -e "$work/enabled" ] ;;
    is-active) [ -e "$work/active" ] ;;
  esac
else
  $name "\$@"
fi
code=\$?
[ -z "\${interrupted:-}" ] || [ "\$STOP_WHEN" != after ] || kill -\$STOP_BY "\$(cat "$work/pid")"
exit \$code
E2
done
printf '#!/bin/sh\necho 0\n' >"$work/bin/id"
printf '#!/bin/sh\n[ -e "%s" ] && [ ! -e "%s" ]\n' "$work/active" "$work/ill" >"$work/bin/curl"
printf '#!/bin/sh\nexit 0\n' >"$work/bin/sleep"
# Every look at the clock takes 20 seconds, so that nothing here waits.
cat >"$work/bin/date" <<E2
#!/bin/sh
[ "\$*" = +%s ] || exec env PATH=$real date "\$@"
echo x >>"$work/clock"
echo \$((\$(wc -l <"$work/clock") * 20))
E2
# shellcheck disable=SC2016 # expanded when it runs
printf '#!/bin/sh\necho "${KERNEL:-6.12.1}"\n' >"$work/bin/uname"
chmod 755 "$work/bin"/*

fresh() {
  rm -rf "$root" "$work/active" "$work/enabled" "$work/ill" "$work/dies-early" "$work/dies-late" "$work/warns" "$work/clock"
  mkdir -p "$root/tmp" "$root/var/tmp" "$root/etc/systemd/system" "$root/usr/local" "$root/sys/kernel/security"
  echo capability,landlock >"$root/sys/kernel/security/lsm"
}

# run VERSION [STOP_AT [STOP_WHEN]]
run() {
  : >"$work/count"
  code=0
  # shellcheck disable=SC2016 # expanded by the inner shell
  env PATH="$work/bin:$real" TMPDIR="$root/tmp" STOP_AT="${2:-0}" STOP_WHEN="${3:-before}" STOP_BY="${STOP_BY:-TERM}" \
    KUANG_ASSUME_DEFAULTS=1 KUANG_OWNER=alice KUANG_MODEL=m KUANG_MODEL_KEY="$key" \
    sh -c 'echo $$ >"$1"; exec sh "$2" --archive "$3" --system' sh "$work/pid" "$work/install.sh" "$work/$1.tar.gz" \
    >"$work/out" 2>&1 </dev/null || code=$?
}

clean() {
  left=$(find "$root/tmp" "$root/var/tmp" -mindepth 1)
  [ -z "$left" ] || fail "$1: temporary files stay: $left"
}

finished() {
  [ "$code" = 0 ] || fail "$1: exit $code"
  [ "$(cat "$root/etc/kuang/credentials/model-key")" = "$key" ] || fail "$1: no credential"
  grep -q "^LoadCredential=model-key:" "$root/etc/systemd/system/kuang.service.d/credentials.conf" || fail "$1: no drop-in"
  grep -q '^base = \["main"\]$' "$root/etc/kuang/config.toml" || fail "$1: the config is not whole"
  [ -e "$work/enabled" ] || fail "$1: not enabled"
  [ -e "$work/active" ] || fail "$1: not started"
  [ ! -e "$root/etc/kuang/.installing" ] || fail "$1: still marked as unfinished"
  clean "$1"
}

installed() { "$root/usr/local/bin/kuang" --version | cut -d' ' -f2; }

same_version() {
  grep -q "^# from $(installed)$" "$root/etc/systemd/system/kuang.service" || fail "$1: the program is $(installed), and the unit is not"
  same_data "$1"
}

# An older version must not go on with data that a newer one has changed.
same_data() {
  [ "$(installed)" != 1.0.0 ] || ! grep -qs "1\.0\.1" "$root/var/lib/private/kuang/kuang.sqlite" || fail "$1: the data is that of 1.0.1"
}

says() { grep -q "$2" "$work/out" || fail "$1: does not say: $2"; }

make_bundle 0.9.9
make_bundle 1.0.0
make_bundle 1.0.1
points=0
for by in TERM INT HUP; do
  for when in before after; do
    n=1
    while :; do
      fresh
      STOP_BY=$by run 1.0.0 $n $when
      at="first install, SIG$by $when step $n"
      clean "$at"
      # Past the last step, nothing was interrupted.
      [ "$(wc -l <"$work/count")" -ge "$n" ] || break
      if [ "$code" != 0 ]; then
        run 1.0.0
        # It was already running when only the documents were missing.
        if grep -q "already at" "$work/out"; then
          [ ! -e "$root/etc/kuang/.installing" ] || fail "$at: called finished too early"
          [ -e "$work/active" ] || fail "$at: called finished without a start"
        else
          finished "$at, second run"
          says "$at, second run" "user add"
        fi
      fi
      n=$((n + 1)) points=$((points + 1))
    done
    finished "uninterrupted"
  done
done

for when in before after; do
  n=1
  while :; do
    fresh
    run 1.0.0
    run 1.0.1 $n $when
    at="update, $when step $n"
    clean "$at"
    [ -e "$work/active" ] || fail "$at: not started again"
    same_version "$at"
    [ "$(wc -l <"$work/count")" -ge "$n" ] || break
    n=$((n + 1)) points=$((points + 1))
  done
  [ "$(installed)" = 1.0.1 ] || fail "the update did not happen"

  # The data of an earlier install is there from the start, so the next run may have to update.
  n=1
  while :; do
    fresh
    mkdir -p "$root/var/lib/private/kuang"
    : >"$root/var/lib/private/kuang/kuang.sqlite"
    run 1.0.0 $n $when
    [ "$(wc -l <"$work/count")" -ge "$n" ] || break
    at="first install with old data, $when step $n, then an update"
    run 1.0.1
    finished "$at"
    [ "$(installed)" = 1.0.1 ] || fail "$at: not installed"
    same_version "$at"
    n=$((n + 1)) points=$((points + 1))
  done
done

# The first health check fails, then the owner edits the unit and starts the service by hand.
repaired() {
  fresh
  : >"$work/ill"
  run 1.0.0
  [ "$code" != 0 ] || fail "an ill service counts as installed"
  rm "$work/ill"
  echo "# mine" >>"$root/etc/systemd/system/kuang.service"
  : >"$work/active"
}

at="update after a repair by hand"
repaired
run 1.0.1
finished_update() {
  says "$at" "Backed up to"
  says "$at" "Updated kuang from 1.0.0 to 1.0.1"
  [ "$(installed)" = 1.0.1 ] || fail "$at: not updated"
  finished "$at"
}
finished_update
says "$at" "user add"
grep -q "^# mine$" "$root/etc/systemd/system/kuang.service" || fail "$at: the edited unit is gone"
[ -f "$root/etc/systemd/system/kuang.service.new" ] || fail "$at: no new unit beside the edited one"

at="downgrade after a repair by hand"
repaired
# A running service is enough, wherever its data is.
rm "$root/var/lib/private/kuang/kuang.sqlite"
run 0.9.9
[ "$code" != 0 ] || fail "$at: exit 0"
says "$at" "downgrade from 1.0.0 to 0.9.9"
[ "$(installed)" = 1.0.0 ] || fail "$at: something changed"
[ -e "$work/active" ] || fail "$at: not running"

at="failing update after a repair by hand"
repaired
: >"$work/ill"
run 1.0.1
[ "$code" != 0 ] || fail "$at: exit 0"
says "$at" "rolled back to 1.0.0"
[ "$(installed)" = 1.0.0 ] || fail "$at: not back"
[ -e "$work/active" ] || fail "$at: not running"
same_data "$at"
grep -q "1\.0\.0" "$root/var/lib/private/kuang/kuang.sqlite" || fail "$at: the data before the update is gone"
grep -q "1\.0\.1" "$root/var/lib/private/kuang.failed."*/kuang.sqlite || fail "$at: the data of 1.0.1 is not kept"

at="same version after a repair by hand"
repaired
run 1.0.0
finished "$at"
if grep -q "Backed up" "$work/out"; then fail "$at: touched a healthy service"; fi

for next in 1.0.0 1.0.1; do
  at="first install that failed before there was data, then $next"
  fresh
  : >"$work/dies-early"
  run 1.0.0
  [ "$code" != 0 ] || fail "$at: exit 0"
  rm "$work/dies-early"
  run $next
  finished "$at"
  [ "$(installed)" = $next ] || fail "$at: not installed"
  same_version "$at"

  at="first install that failed after there was data, then $next"
  fresh
  : >"$work/dies-late"
  run 1.0.0
  [ "$code" != 0 ] || fail "$at: exit 0"
  run $next
  [ "$code" != 0 ] || fail "$at: exit 0 while it still fails"
  says "$at" "1.0.0 is not running"
  [ "$(installed)" = 1.0.0 ] || fail "$at: not back"
  rm "$work/dies-late"
  run $next
  finished "$at"
  says "$at" "1.0.0 is not running"
  says "$at" "Backed up to"
  [ "$(installed)" = $next ] || fail "$at: not installed"
  same_version "$at"
done

at="update after an edit of the unit of a first install that failed"
fresh
: >"$work/dies-early"
run 1.0.0
rm "$work/dies-early"
echo "# mine" >>"$root/etc/systemd/system/kuang.service"
run 1.0.1
finished_update
grep -q "^# mine$" "$root/etc/systemd/system/kuang.service" || fail "$at: the edited unit is gone"

for when in before after; do
  n=1
  while :; do
    fresh
    : >"$work/dies-early"
    run 1.0.0
    rm "$work/dies-early"
    run 1.0.1 $n $when
    [ "$(wc -l <"$work/count")" -ge "$n" ] || break
    at="first install that failed, then another version, $when step $n"
    run 1.0.1
    finished "$at"
    same_version "$at"
    n=$((n + 1)) points=$((points + 1))
  done
done

at="update of a service that has stopped working"
fresh
run 1.0.0
rm "$work/active"
run 1.0.1
finished_update
says "$at" "1.0.0 is not running"

for next in 1.0.0 1.0.1; do
  at="a warning of check-config with $next"
  [ $next != 1.0.0 ] || fresh
  : >"$work/warns"
  run $next
  finished "$at"
  [ "$(grep -c "^Warning: look here$" "$work/out")" = 1 ] || fail "$at: not said once"
done

fresh
KERNEL=6.8.0-1 run 1.0.0
grep -q "Linux 6.8.0-1 cannot fully confine commands and file access" "$work/out" || fail "no warning on an old kernel"
fresh
echo capability,yama >"$root/sys/kernel/security/lsm"
run 1.0.0
grep -q "Landlock is switched off" "$work/out" || fail "no warning without Landlock"
fresh
run 1.0.0
if grep -q "Warning" "$work/out"; then fail "a warning without a reason"; fi

echo "install.sh: finished after $points interruptions"
