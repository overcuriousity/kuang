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
sed -e "s|@APP@|kuang|g; s|@VERSION@|0|g; s|@REPO@|o/k|g" \
  -e "s|/etc/\([\$s]\)|$root/etc/\1|g; s|/var/\(tmp\|lib\|backups\)|$root/var/\1|g; s|/usr/local|$root/usr/local|g; s|/sys/kernel|$root/sys/kernel|g" \
  "$here/install.sh" >"$work/install.sh"

make_bundle() {
  dir=$work/b/kuang-$1
  rm -rf "$work/b"
  mkdir -p "$dir"
  printf '#!/bin/sh\ncase "$*" in\n  --version) echo "kuang %s" ;;\n  *check-config) echo bind=127.0.0.1:8080; echo public_url=http://localhost:8080 ;;\nesac\n' "$1" >"$dir/kuang"
  chmod 755 "$dir/kuang"
  echo kuang >"$dir/name"
  cp "$here/deploy/kuang.service" "$here/config.example.toml" "$dir/"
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
    enable|start|restart) echo "\$*" >>"$work/service" ;;
    is-enabled) grep -q enable "$work/service" ;;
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
printf '#!/bin/sh\nexit 0\n' >"$work/bin/curl"
# shellcheck disable=SC2016 # expanded when it runs
printf '#!/bin/sh\necho "${KERNEL:-6.12.1}"\n' >"$work/bin/uname"
chmod 755 "$work/bin"/*

fresh() {
  rm -rf "$root" "$work/service"
  mkdir -p "$root/tmp" "$root/var/tmp" "$root/etc/systemd/system" "$root/usr/local" "$root/sys/kernel/security"
  echo capability,landlock >"$root/sys/kernel/security/lsm"
  : >"$work/service"
}

# run VERSION [STOP_AT [STOP_WHEN]]
run() {
  : >"$work/count"
  code=0
  # shellcheck disable=SC2016 # expanded by the inner shell
  env PATH="$work/bin:$real" TMPDIR="$root/tmp" STOP_AT="${2:-0}" STOP_WHEN="${3:-before}" STOP_BY="${STOP_BY:-TERM}" \
    KUANG_ASSUME_DEFAULTS=1 KUANG_OWNER=mario KUANG_MODEL=m KUANG_MODEL_KEY="$key" \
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
  [ "$(tail -n 2 "$work/service")" = "$(printf 'enable kuang\nrestart kuang')" ] || fail "$1: not enabled and started"
  grep -q "user add" "$work/out" || fail "$1: does not say how to add a user"
  clean "$1"
}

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
          grep -q "^restart kuang$" "$work/service" || fail "$at: called finished without a start"
        else
          finished "$at, second run"
        fi
      fi
      n=$((n + 1)) points=$((points + 1))
    done
    finished "uninterrupted"
  done
done

n=1
while :; do
  fresh
  run 1.0.0
  run 1.0.1 $n
  at="update, step $n"
  clean "$at"
  [ -x "$root/usr/local/bin/kuang" ] || fail "$at: no program any more"
  [ -f "$root/etc/systemd/system/kuang.service" ] || fail "$at: no unit any more"
  [ "$(wc -l <"$work/count")" -ge "$n" ] || break
  n=$((n + 1)) points=$((points + 1))
done
[ "$("$root/usr/local/bin/kuang" --version)" = "kuang 1.0.1" ] || fail "the update did not happen"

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
