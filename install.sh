#!/bin/sh
# Installer for an oc app: first install, update and rollback under systemd, or the binary alone
# for one user. Never calls sudo; with --archive it never uses the network.
# bundle.sh fills in the app, version and repository below.

# Everything sits in main, called on the last line, so a cut-off download runs nothing.
main() {
  set -eu

  app=@APP@
  version=@VERSION@
  repo=@REPO@

  usage() {
    echo "Usage: install.sh [--archive FILE] [--system] [--prefix DIR]" >&2
    exit 2
  }
  die() { echo "$*" >&2; exit 1; }
  say() { echo "$*"; }

  # dash runs the EXIT trap on `exit` but not on a signal, so every signal has to end in an `exit`.
  exit_on_signal() { trap 'exit 130' INT TERM HUP; }

  # Placeholders bundle.sh has not replaced, as in the template itself.
  baked() { case "$1" in @*@) return 1 ;; esac; }

  env_of() { eval "printf '%s' \"\${${envp}_$1:-}\""; }

  interactive() {
    [ "$(env_of ASSUME_DEFAULTS)" = 1 ] && return 1
    # stdin is the script itself under curl | sh, so questions go to the terminal.
    [ -t 0 ] || (true </dev/tty) 2>/dev/null
  }

  # ask VAR NAME PROMPT DEFAULT: ${envp}_NAME presets the answer and skips the question.
  ask() {
    ask_v=$(env_of "$2")
    if [ -z "$ask_v" ] && interactive; then
      printf '%s [%s]: ' "$3" "$4" >/dev/tty
      read -r ask_v </dev/tty || ask_v=""
    fi
    [ -n "$ask_v" ] || ask_v=$4
    eval "$1=\$ask_v"
  }

  # put_secret NAME VALUE: a root-only credential file, handed to the service with LoadCredential=.
  put_secret() {
    case "$1" in ''|*[!A-Za-z0-9_-]*) die "Invalid credential name: $1" ;; esac
    mkdir -p "$work/credentials"
    (umask 077 && printf '%s' "$2" >"$work/credentials/$1")
    echo "LoadCredential=$1:/etc/$app/credentials/$1" >>"$work/credentials.conf"
  }

  # ask_secret VAR NAME PROMPT: like ask, but the answer does not show on the terminal.
  ask_secret() {
    ask_v=$(env_of "$2")
    if [ -z "$ask_v" ] && interactive; then
      tty_was=$(stty -g </dev/tty)
      trap 'stty "$tty_was" </dev/tty; exit 130' INT TERM HUP
      printf '%s: ' "$3" >/dev/tty
      stty -echo </dev/tty
      read -r ask_v </dev/tty || ask_v=""
      stty "$tty_was" </dev/tty
      exit_on_signal
      echo >/dev/tty
    fi
    eval "$1=\$ask_v"
  }

  ask_app() {
    owner="" model_url="" model="" key="" # set by ask, through eval
    ask owner OWNER "Your username" ""
    ask model_url MODEL_URL "Address of the model server (OpenAI-compatible)" http://127.0.0.1:11434/v1
    ask model MODEL "Name of the model" ""
    ask_secret key MODEL_KEY "Key of the model server (empty: none)"
    [ -n "$owner" ] || die "Kuang needs an owner; set ${envp}_OWNER to your username. Nothing was written."
    [ -n "$model" ] || die "Kuang needs a model; set ${envp}_MODEL to its name. Nothing was written."
    case "$owner$model_url$model" in
      *[\"\\]*) die "Quotes and backslashes are not allowed in the owner, the address or the model. Nothing was written." ;;
    esac
    {
      printf '\n[app]\nowner = "%s"\n' "$owner"
      printf '\n[[app.backends]]\nname = "main"\nprovider = "openai"\nbase_url = "%s"\nmodel = "%s"\n' "$model_url" "$model"
      if [ -n "$key" ]; then
        put_secret model-key "$key"
        echo "api_key = \"file:///run/credentials/$app.service/model-key\""
      fi
      printf '\n[app.roles]\nbase = ["main"]\n'
    } >>"$staged"
  }

  # The server is useful without the sandbox too, so this only warns.
  check_kernel() {
    kernel=$(uname -r)
    if [ "$(printf '6.12\n%s\n' "$kernel" | sort -V | head -n 1)" != 6.12 ]; then
      echo "Warning: Linux $kernel cannot fully confine commands and file access, so the tools for both stay off. Use Linux 6.12 or later." >&2
    elif lsm=$(cat /sys/kernel/security/lsm 2>/dev/null); then
      case ",$lsm," in
        *,landlock,*) ;;
        *) echo "Warning: Landlock is switched off, so the tools for commands and files stay off. Add landlock to the kernel's lsm= option." >&2 ;;
      esac
    fi
  }

  # The user is named so that the command shares the running service's dynamic user; with another one,
  # systemd would hand the data directory to it.
  say_add_user() {
    say ""
    say "Add your account; this prints its password once:"
    say "  systemd-run --pty --wait -p DynamicUser=yes -p User=$app -p StateDirectory=$app \\"
    say "    $bin --config /etc/$app/config.toml user add ${owner:-<app.owner>} --admin"
  }

  fetch() {
    if ! baked "$app" || ! baked "$version" || ! baked "$repo"; then
      die "This copy of install.sh has no release baked in; pass --archive FILE."
    fi
    command -v curl >/dev/null 2>&1 || die "curl is needed to download the release; or pass --archive FILE."
    case "$(uname -m)" in
      x86_64|amd64) target=x86_64-unknown-linux-musl ;;
      aarch64|arm64) target=aarch64-unknown-linux-musl ;;
      *) die "No release build for $(uname -m)." ;;
    esac
    name="$app-$version-$target-offline.tar.gz"
    base="https://github.com/$repo/releases/download/v$version"
    say "Downloading $name"
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/$name" "$base/$name" || die "Download failed: $base/$name"
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/SHA256SUMS" "$base/SHA256SUMS" || die "Download failed: $base/SHA256SUMS"
    grep "  $name\$" "$work/SHA256SUMS" >"$work/sum" || die "SHA256SUMS does not list $name."
    (cd "$work" && sha256sum -c --quiet sum >/dev/null 2>&1) || die "Checksum mismatch: $name. The download is damaged or was altered."
    verify_provenance "$work/$name"
    archive="$work/$name"
  }

  verify_provenance() {
    mode=$(env_of VERIFY)
    [ "$mode" = 0 ] && { say "Skipping the provenance check (${envp}_VERIFY=0)."; return 0; }
    if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1 && gh api rate_limit --silent >/dev/null 2>&1; then
      gh attestation verify "$1" --repo "$repo" >"$work/attest.log" 2>&1 || {
        cat "$work/attest.log" >&2
        die "Provenance check failed for $(basename "$1"). Nothing was installed."
      }
      say "Provenance verified."
    elif [ "$mode" = 1 ]; then
      die "${envp}_VERIFY=1 needs gh, signed in and able to reach GitHub, to check provenance."
    else
      echo "Warning: gh is missing, not signed in or offline; provenance not checked. Set ${envp}_VERIFY=1 to require it." >&2
    fi
  }

  is_loopback_bind() {
    case "$1" in 127.*|'[::1]':*) return 0 ;; *) return 1 ;; esac
  }

  # stage_config BIND PUBLIC_URL: the example config with both values set, in "$staged".
  stage_config() {
    awk -v bind="$1" -v url="$2" '
      function rest() {
        if (!b) print "bind = \"" bind "\""
        if (!u && url != "") print "public_url = \"" url "\""
        b = u = 1
      }
      /^\[/ { rest() }
      !b && /^#? *bind *=/ { print "bind = \"" bind "\""; b = 1; next }
      !u && /^#? *public_url *=/ { if (url != "") print "public_url = \"" url "\""; else print; u = 1; next }
      { print }
      END { rest() }
    ' "$bundle/config.example.toml" >"$staged"
  }

  # check_config BIN CONFIG: runs check-config with the unit's Environment=, sets cc_bind and cc_url.
  check_config() {
    cc_bin=$1
    cc_cfg=$2
    env_line=""
    [ -f "$unit" ] && env_line=$(systemctl show -p Environment --value "$app" 2>/dev/null || true)
    # systemctl show quotes each KEY=VALUE word shell-style, so eval splits them as the unit sees them.
    # env -i keeps root's own overrides out of the check.
    if ! (eval "set -- $env_line"; env -i PATH="$PATH" "$@" "$cc_bin" --config "$cc_cfg" check-config) >"$work/check.out" 2>&1; then
      return 1
    fi
    cc_bind=$(sed -n 's/^bind=//p' "$work/check.out")
    cc_url=$(sed -n 's/^public_url=//p' "$work/check.out")
    [ -n "$cc_bind" ] && [ -n "$cc_url" ]
  }

  # Of the last check, which has passed.
  say_warnings() { sed -n '/^Warning: /p' "$work/check.out" >&2; }

  # wait_healthy BIND PUBLIC_URL
  wait_healthy() {
    if command -v curl >/dev/null 2>&1; then
      port=${1##*:}
      addr=${1%:*}
      case "$addr" in 0.0.0.0) addr=127.0.0.1 ;; '[::]') addr='[::1]' ;; esac
      host=${2#*://}
      host=${host%%/*}
      deadline=$(($(date +%s) + 30))
      while [ "$(date +%s)" -lt "$deadline" ]; do
        # A proxy from the environment would answer for loopback, or not at all.
        curl -fsS --noproxy '*' -o /dev/null --max-time 2 -H "Host: $host" "http://$addr:$port/healthz" 2>/dev/null && return 0
        sleep 1
      done
      return 1
    fi
    # Without curl, Type=notify readiness is all there is.
    systemctl is-active --quiet "$app"
  }

  install_bin() {
    mkdir -p "$(dirname "$bin")" && install -m 0755 "$1" "$bin.new" && mv -f "$bin.new" "$bin"
  }

  # The unit names /usr/local/bin; point it at the chosen prefix.
  stage_unit() {
    sed "s|/usr/local/bin/|$prefix/bin/|g" "$bundle/$app.service" >"$work/unit"
  }

  sum_of() { sha256sum "$1" | cut -d' ' -f1; }

  summary() {
    say ""
    say "$app $version is running."
    say "  Address:  $cc_url"
    say "  Config:   /etc/$app/config.toml"
    say "  Status:   systemctl status $app"
    say "  Logs:     journalctl -u $app -f"
  }

  first_install() {
    owner="" # stays empty when there is a config already
    # Commands can use all of /tmp, so check-config refuses a config that lies there.
    stage_dir=$(mktemp -d /var/tmp/kuang-install.XXXXXX)
    staged="$stage_dir/config.toml"
    if [ -f "/etc/$app/config.toml" ]; then
      say "Keeping the existing /etc/$app/config.toml."
      cp "/etc/$app/config.toml" "$staged"
    else
      bind="" url="" # set by ask, through eval
      ask bind BIND "Listen address" 127.0.0.1:8080
      if is_loopback_bind "$bind"; then
        ask url PUBLIC_URL "Public URL users type (empty: http://localhost only)" ""
      else
        ask url PUBLIC_URL "Public URL users type, e.g. https://$app.example.org" ""
      fi
      if [ -z "$url" ] && ! is_loopback_bind "$bind"; then
        die "public_url is required when binding to $bind; set ${envp}_PUBLIC_URL. Nothing was written."
      fi
      case "$bind$url" in *[\"\\]*) die "Quotes and backslashes are not allowed in bind or public_url." ;; esac
      stage_config "$bind" "$url"
      ask_app
    fi
    check_config "$bundle/$app" "$staged" || {
      cat "$work/check.out" >&2
      die "check-config refused the config. Nothing was written."
    }
    say_warnings

    install_bin "$bundle/$app"
    mkdir -p "/etc/$app"
    if [ -f "$work/credentials.conf" ]; then
      install -d -m 0700 "/etc/$app/credentials"
      for f in "$work/credentials"/*; do
        install -m 0600 "$f" "/etc/$app/credentials/$(basename "$f")"
      done
      mkdir -p "/etc/systemd/system/$app.service.d"
      { echo "[Service]"; cat "$work/credentials.conf"; } >"/etc/systemd/system/$app.service.d/credentials.conf"
    fi
    # After the credentials and in one step: once there is a config, a next run asks nothing any more.
    if [ ! -f "/etc/$app/config.toml" ]; then
      # World-readable because the service runs as a dynamic user; secrets go in as credentials.
      install -m 0644 "$staged" "/etc/$app/config.toml.new"
      mv "/etc/$app/config.toml.new" "/etc/$app/config.toml"
      say "Wrote /etc/$app/config.toml"
    fi
    # Until the service has answered or has data, a next run goes on here instead of updating.
    : >"/etc/$app/.installing"
    stage_unit
    # Beside the new sum, a unit from an earlier try would look edited.
    rm -f "$unit"
    # The sum comes first, or an update after an interruption would take the unit for an edited one.
    sum_of "$work/unit" >"/etc/$app/.unit.sha256"
    install -m 0644 "$work/unit" "$unit.new"
    mv "$unit.new" "$unit"
    systemctl daemon-reload
    if ! systemctl enable "$app" || ! systemctl restart "$app" || ! wait_healthy "$cc_bind" "$cc_url"; then
      die "$app did not become healthy. See: journalctl -u $app -n 50"
    fi
    rm -f "/etc/$app/.installing"
    summary
    say_add_user
  }

  # DynamicUser keeps StateDirectory under /var/lib/private.
  find_state() {
    state=""
    for d in "/var/lib/private/$app" "/var/lib/$app"; do
      if [ -d "$d" ]; then state=$d; break; fi
    done
  }

  # A first install that only its marker still calls unfinished has something to lose, so it gets an update.
  # So does one whose unit was edited since.
  in_use() {
    find_state
    [ "$(cat "/etc/$app/.unit.sha256" 2>/dev/null)" != "$(sum_of "$unit")" ] ||
      { [ -n "$state" ] && [ -f "$state/$app.sqlite" ]; } ||
      systemctl is-active --quiet "$app"
  }

  healthy() {
    systemctl is-active --quiet "$app" && check_config "$bin" "/etc/$app/config.toml" && wait_healthy "$cc_bind" "$cc_url"
  }

  backup() {
    mkdir -p "/var/backups/$app"
    chmod 0700 "/var/backups/$app"
    stamp=$(date -u +%Y%m%dT%H%M%SZ)
    bdir="/var/backups/$app/$stamp"
    n=1
    until mkdir "$bdir" 2>/dev/null; do
      [ -e "$bdir" ] || die "Cannot create $bdir; $unchanged."
      n=$((n + 1))
      bdir="/var/backups/$app/$stamp-$n"
    done
    trap 'rm -rf "$bdir"; systemctl start "$app" || true; die "Interrupted during the backup; nothing changed."' INT TERM HUP
    # Stopped first so the SQLite files, WAL included, are consistent.
    systemctl stop "$app"
    find_state
    if ! { cp -a "$bin" "$bdir/$app" && cp -a "$unit" "$bdir/$app.service" &&
      { [ ! -f "/etc/$app/.unit.sha256" ] || cp -a "/etc/$app/.unit.sha256" "$bdir/unit.sha256"; } &&
      { [ -z "$state" ] || cp -a "$state" "$bdir/state"; }; }; then
      rm -rf "$bdir"
      systemctl start "$app" || true
      die "Backup to $bdir failed; $unchanged."
    fi
    # dash runs no EXIT trap on a fatal signal, so an interrupted update rolls back here.
    new_ran=0
    trap rollback INT TERM HUP
    say "Backed up to $bdir"
  }

  prune_backups() {
    find "/var/backups/$app" -mindepth 1 -maxdepth 1 -type d \( -name '????????T??????Z' -o -name '????????T??????Z-*' \) |
      LC_ALL=C sort -r | tail -n +3 | while read -r d; do
      rm -rf "$d"
    done
  }

  # Called as `... || rollback` or from a signal trap, so every step is checked by hand.
  # Signals are ignored from here on; rollback always ends the script.
  rollback() {
    trap '' INT TERM HUP
    rb_ok=1
    systemctl stop "$app" 2>/dev/null || true
    { cp -a "$bdir/$app" "$bin.new" && mv -f "$bin.new" "$bin"; } || rb_ok=0
    { cp -a "$bdir/$app.service" "$unit.old" && mv -f "$unit.old" "$unit"; } || rb_ok=0
    if [ -f "$bdir/unit.sha256" ]; then
      cp -a "$bdir/unit.sha256" "/etc/$app/.unit.sha256" || rb_ok=0
    else
      rm -f "/etc/$app/.unit.sha256" || rb_ok=0
    fi
    # Only a started new binary can have migrated the data.
    if [ "$rb_ok" = 1 ] && [ "$new_ran" = 1 ] && [ -n "$state" ]; then
      failed="$state.failed.$(basename "$bdir")"
      if mv "$state" "$failed"; then
        if cp -a "$bdir/state" "$state"; then
          say "The data the new version left is in $failed."
        else
          rm -rf "$state"
          mv "$failed" "$state" || true
          rb_ok=0
        fi
      else
        rb_ok=0
      fi
    fi
    systemctl daemon-reload || rb_ok=0
    if [ "$rb_ok" != 1 ]; then
      # Disabled so a reboot does not start a half-restored install.
      systemctl disable "$app" 2>/dev/null || true
      die "update to $version failed and rollback failed; the old version is in $bdir; restore it by hand (see AIRGAP.md). $app is stopped and disabled."
    fi
    systemctl reset-failed "$app" 2>/dev/null || true
    systemctl start "$app" || die "update to $version failed, rolled back to $old, but $old did not start. See: journalctl -u $app -n 50"
    die "update to $version failed, rolled back to $old. See: journalctl -u $app -n 50"
  }

  # Runs as `replace || rollback`, where set -e is off, so every step is chained.
  replace() {
    install_bin "$bundle/$app" && stage_unit || return 1
    new_sum=$(sum_of "$work/unit")
    cur_sum=$(sum_of "$unit")
    if [ "$(cat "/etc/$app/.unit.sha256" 2>/dev/null)" = "$cur_sum" ] || [ "$cur_sum" = "$new_sum" ]; then
      install -m 0644 "$work/unit" "$unit" && echo "$new_sum" >"/etc/$app/.unit.sha256" || return 1
    else
      install -m 0644 "$work/unit" "$unit.new" || return 1
      say "$unit was edited, so it stays; the new unit is $unit.new."
    fi
    systemctl daemon-reload
  }

  update() {
    check_config "$bundle/$app" "/etc/$app/config.toml" || {
      cat "$work/check.out" >&2
      die "check-config of $version refused /etc/$app/config.toml; $unchanged."
    }
    say_warnings
    backup
    replace || rollback

    new_ran=1
    if systemctl is-enabled --quiet "$app"; then
      systemctl restart "$app" || rollback
    else
      systemctl enable --now "$app" || rollback
    fi
    wait_healthy "$cc_bind" "$cc_url" || rollback
    exit_on_signal
    prune_backups || echo "Warning: could not prune old backups in /var/backups/$app." >&2
    say "Updated $app from $old to $version."
    summary
    [ "$unfinished" = 0 ] || say_add_user
  }

  archive=""
  system=0
  prefix=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --archive) [ $# -ge 2 ] || usage; archive=$2; shift 2 ;;
      --system) system=1; shift ;;
      --prefix) [ $# -ge 2 ] || usage; prefix=$2; shift 2 ;;
      -h|--help) usage ;;
      *) echo "Unknown option: $1" >&2; usage ;;
    esac
  done
  if [ -z "$prefix" ]; then
    if [ "$system" -eq 1 ]; then prefix=/usr/local; else prefix="${HOME:-}/.local"; fi
  fi
  if [ -n "$archive" ] && [ ! -f "$archive" ]; then die "Archive not found: $archive"; fi
  if [ "$system" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
    die "Run as root for --system; this script never calls sudo."
  fi

  work="" stage_dir=""
  trap 'rm -rf "$work" "$stage_dir"' EXIT
  exit_on_signal
  work=$(mktemp -d)
  envp=$(printf '%s' "$app" | tr 'a-z-' 'A-Z_')
  [ -n "$archive" ] || fetch

  mkdir "$work/x"
  tar -C "$work/x" -xzf "$archive"
  set -- "$work/x"/*/
  if [ $# -ne 1 ] || [ ! -d "$1" ]; then die "The archive should contain exactly one directory."; fi
  bundle=${1%/}

  if ! (cd "$bundle" && sha256sum -c --quiet SHA256SUMS) >"$work/sums.log" 2>&1; then
    bad=$(grep -v ': OK$' "$work/sums.log" | head -n 1 | cut -d: -f1)
    die "Checksum mismatch: ${bad:-SHA256SUMS}. The bundle is damaged or was altered."
  fi

  name=$(head -n 1 "$bundle/name")
  case "$name" in ''|*[!a-z0-9_-]*) die "The bundle names an invalid app: $name" ;; esac
  if baked "$app"; then
    [ "$name" = "$app" ] || die "The bundle is for $name, this installer for $app."
  else
    app=$name
    envp=$(printf '%s' "$app" | tr 'a-z-' 'A-Z_')
  fi
  bin="$prefix/bin/$app"

  if [ "$system" -eq 1 ]; then
    version=$("$bundle/$app" --version 2>/dev/null | cut -d' ' -f2)
    [ -n "$version" ] || die "Cannot run $bundle/$app (wrong architecture, or $work is mounted noexec; set TMPDIR elsewhere)."
    unit="/etc/systemd/system/$app.service"
    unfinished=0
    [ ! -f "/etc/$app/.installing" ] || unfinished=1
    if [ ! -f "$unit" ] || { [ "$unfinished" = 1 ] && ! in_use; }; then
      first_install
    else
      rm -f "/etc/$app/.installing"
      [ -x "$bin" ] || die "$unit exists but $bin does not; restore it or remove the unit."
      old=$("$bin" --version 2>/dev/null | cut -d' ' -f2)
      [ -n "$old" ] || die "Cannot run $bin to read the installed version."
      force=$(env_of FORCE)
      if healthy; then was_healthy=1; else was_healthy=0; fi
      if [ "$old" = "$version" ] && [ "$was_healthy" = 1 ] && [ "$force" != 1 ]; then
        say "$app is already at $version; set ${envp}_FORCE=1 to reinstall."
        [ "$unfinished" = 0 ] || say_add_user
        exit 0
      fi
      # Migrations ignore unknown ones, so an older binary would start quietly on a newer schema.
      # Versions are CalVer without pre-release suffixes, so sort -V orders them.
      if [ "$old" != "$version" ] && [ "$(printf '%s\n%s\n' "$old" "$version" | sort -V | head -n 1)" = "$version" ] && [ "$force" != 1 ]; then
        die "downgrade from $old to $version; set ${envp}_FORCE=1 to do it anyway."
      fi
      unchanged="nothing changed; $old keeps running"
      if [ "$was_healthy" = 0 ]; then
        unchanged="nothing changed; $old still needs a repair"
        say "$app $old is not running or does not answer. It is backed up, then $version is started in its place."
      fi
      update
    fi
  else
    install_bin "$bundle/$app"
    say "Installed $bin"
  fi

  doc="$prefix/share/$app"
  mkdir -p "$doc"
  for f in nginx.conf AIRGAP.md THIRD-PARTY-LICENSES config.example.toml; do
    if [ -f "$bundle/$f" ]; then install -m 0644 "$bundle/$f" "$doc/$f"; fi
  done
  say "Reverse proxy template: $doc/nginx.conf"
  check_kernel
}

main "$@"
