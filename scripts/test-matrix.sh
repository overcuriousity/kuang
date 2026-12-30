#!/bin/sh
# Runs tests/matrix_live.rs against a real homeserver: Synapse from PyPI, in a temporary folder and on localhost only.
# It is a tool for this test and is not shipped. Needs python3.12 or later with venv, and curl. Its version and those of
# what it needs are in synapse-requirements.txt. Arguments go to the tests, such as the name of one.
set -eu

here=$(cd "$(dirname "$0")/.." && pwd)
requirements=$here/scripts/synapse-requirements.txt
version=$(sed -n 's/^matrix-synapse==\([^ ]*\).*/\1/p' "$requirements")
work=$(mktemp -d /var/tmp/kuang-synapse.XXXXXX)
control=$work/synapse
trap '[ ! -x "$control" ] || "$control" stop; rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM

began=$(date +%s)
python3 -m venv "$work/venv"
"$work/venv/bin/pip" install --quiet --disable-pip-version-check \
  --require-hashes --only-binary :all: -r "$requirements"
port=$("$work/venv/bin/python" -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
secret=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
url=http://127.0.0.1:$port

cat >"$work/homeserver.yaml" <<YAML
server_name: test
report_stats: false
public_baseurl: $url/
pid_file: $work/pid
signing_key_path: $work/signing.key
media_store_path: $work/media
max_upload_size: 2000000
log_config: $work/log.yaml
registration_shared_secret: $secret
macaroon_secret_key: $secret
form_secret: $secret
trusted_key_servers: []
federation_domain_whitelist: []
presence: { enabled: false }
listeners:
  - { port: $port, bind_addresses: [127.0.0.1], type: http, tls: false, resources: [{ names: [client], compress: false }] }
database: { name: sqlite3, args: { database: $work/homeserver.db } }
rc_message: &much { per_second: 1000, burst_count: 1000 }
rc_registration: *much
rc_login: { address: *much, account: *much, failed_attempts: *much }
rc_joins: { local: *much, remote: *much }
rc_invites: { per_room: *much, per_user: *much, per_issuer: *much }
rc_key_requests: *much
rc_room_creation: *much
YAML
cat >"$work/log.yaml" <<YAML
version: 1
formatters: { plain: { format: '%(asctime)s %(levelname)s %(name)s %(message)s' } }
handlers: { file: { class: logging.FileHandler, filename: $work/log, formatter: plain } }
root: { level: WARNING, handlers: [file] }
YAML

# The tests stop and start it too.
cat >"$control" <<CONTROL
#!/bin/sh
set -eu
case \$1 in
  start)
    cd "$work"
    "$work/venv/bin/python" -m synapse.app.homeserver -c homeserver.yaml --generate-keys >>out 2>&1
    "$work/venv/bin/python" -m synapse.app.homeserver -c homeserver.yaml >>out 2>&1 &
    echo \$! >running
    for _ in \$(seq 300); do
      if curl --noproxy 127.0.0.1 -fs "$url/_matrix/client/versions" >/dev/null; then exit 0; fi
      kill -0 "\$(cat running)" 2>/dev/null || break
      sleep 0.2
    done
    cat out log >&2
    exit 1 ;;
  stop)
    [ -f "$work/running" ] || exit 0
    pid=\$(cat "$work/running")
    rm "$work/running"
    kill "\$pid" 2>/dev/null || exit 0
    while kill -0 "\$pid" 2>/dev/null; do sleep 0.1; done ;;
  register)
    "$work/venv/bin/register_new_matrix_user" -c "$work/homeserver.yaml" --no-admin -u "\$2" -p "\$3" "$url" ;;
  to-device)
    # As from a federated server, whose messages to devices Synapse does not look into. Only while it is stopped.
    "$work/venv/bin/python" - "$work/homeserver.db" "\$2" "\$3" <<'PYTHON'
import sqlite3, sys
path, user, message = sys.argv[1:]
with sqlite3.connect(path) as db:
    last = db.execute("SELECT max(stream_id) FROM (SELECT stream_id FROM device_inbox UNION ALL SELECT stream_id "
                      "FROM stream_positions WHERE stream_name = 'to_device')").fetchone()[0] or 0
    devices = db.execute("SELECT device_id FROM devices WHERE user_id = ? AND NOT hidden", (user,)).fetchall()
    assert devices
    for (device,) in devices:
        db.execute("INSERT INTO device_inbox (user_id, device_id, stream_id, message_json, instance_name) "
                   "VALUES (?, ?, ?, ?, 'master')", (user, device, last + 1000, message))
PYTHON
    ;;
esac
CONTROL
chmod 700 "$control"
"$control" start
echo "Synapse $version runs after $(($(date +%s) - began)) s."

cd "$here"
export KUANG_TEST_HOMESERVER="$url" KUANG_TEST_SYNAPSE="$control"
# Those that stop the homeserver run one after the other.
cargo test --locked --test matrix_live --no-run
cargo test --locked --test matrix_live -- --ignored --skip the_homeserver_is_stopped "$@"
cargo test --locked --test matrix_live -- --ignored --test-threads=1 the_homeserver_is_stopped
echo "Finished after $(($(date +%s) - began)) s."
