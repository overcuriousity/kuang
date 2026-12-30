# Airgapped install

Every release can be installed on a machine with no network access.

## What to carry across

Download these from the release page on a connected machine:

| File | Purpose |
|---|---|
| `kuang-<version>-x86_64-unknown-linux-musl-offline.tar.gz` (or `aarch64`) | static binary, `install.sh`, systemd unit, nginx template, example config, licences, `SHA256SUMS` |
| `install.sh` | the installer, also inside each bundle |
| `SHA256SUMS` | checksums of the release files |
| `kuang-<version>-src-vendored.tar.gz` | optional: source with every dependency vendored, to build without network |

Check the downloads before you carry them across:

```sh
sha256sum -c SHA256SUMS --ignore-missing
```

The release also carries build-provenance attestations. On a connected machine, check them with `gh attestation verify <file> --repo overcuriousity/kuang`, where `overcuriousity/kuang` is the repository the release came from.

## Install

With `--archive` the installer never uses the network. It never calls `sudo`.

For your user only, into `~/.local/bin`:

```sh
sh install.sh --archive kuang-<version>-x86_64-unknown-linux-musl-offline.tar.gz
```

As a system service, run as root. Commands and the file tools need Linux 6.12 or later with Landlock switched on; otherwise the installer warns and they stay off, unless `app.sandbox.allow_weaker` is set. This installs to `/usr/local/bin`, sets up a hardened systemd unit and creates `/etc/kuang/config.toml`:

```sh
sh install.sh --archive kuang-<version>-x86_64-unknown-linux-musl-offline.tar.gz --system
```

The installer checks every file against the bundle's `SHA256SUMS`. If any file has changed, it stops with "Checksum mismatch".

### Online install

On a machine that can reach GitHub, the installer downloads the bundle itself and checks it against the release's `SHA256SUMS`. For one release:

```sh
curl -fsSL https://github.com/overcuriousity/kuang/releases/download/v<version>/install.sh | sudo sh -s -- --system
```

For the latest release, use `https://github.com/overcuriousity/kuang/releases/latest/download/install.sh`. Leave out `sudo` and `--system` for a user install. Run the same command again to update: the latest URL moves to each new release.

## Update and rollback

Run the new release's `install.sh` the same way as the first install (`--system`, as root). It finds the installed service and updates it:

1. It runs the new binary's `check-config` against `/etc/kuang/config.toml`. If that fails, nothing changes and the old version keeps running.
2. It stops the service and copies the binary, the unit and the state directory to `/var/backups/kuang/<UTC timestamp>/`. The newest two backups are kept; older ones are deleted.
3. It replaces the binary. If you have not edited the unit, it replaces that too; otherwise your unit stays and the new one is written as `kuang.service.new`. Drop-ins are never touched.
4. It restarts the service and waits for it to report ready and answer `/healthz`. If either fails, it restores the backup, starts the old version and exits non-zero with "update to X failed, rolled back to Y".

The state directory holds the workspace too, which has no size limit, so each update copies all of it; leave room on `/var` for four times its size. Conversations are never deleted automatically.

The installer refuses to install an older version over a newer one ("downgrade from Y to X"), because an older binary would start on a newer database schema. It also stops with "already at X" for the same version if the service is healthy. `KUANG_FORCE=1` overrides both. If the installed version is not running or does not answer, the installer says so, then backs it up and updates it all the same.

The check runs as root, outside the service. With Matrix or Signal in the config, it asks the homeserver whether it is there and `signal-cli` for its version, but only if nobody else than root can change that program. What is wrong with these is a warning and does not stop the update. It uses the unit's `Environment=` lines, so drop-in overrides count. It does not read `EnvironmentFile=`, and a secret file it cannot read (such as one under `/run/credentials/`) is skipped. A setting that comes only from there is first tested when the service starts, and a failure then triggers the rollback. A `_FILE` variable for a setting that is not a secret, such as `KUANG__BIND_FILE`, must point at a file root can read, or the check fails.

After a rollback, the data the new version left is kept as `/var/lib/private/kuang.failed.<backup name>`; delete it by hand once you no longer need it.

If the rollback itself fails, the installer leaves the service stopped and disabled and names the backup directory. To go back by hand, stop the service, then copy from a backup directory: `kuang` to the installed binary (`/usr/local/bin/kuang` by default, `<prefix>/bin/kuang` with `--prefix`), `kuang.service` to `/etc/systemd/system/`, and `state` to `/var/lib/private/kuang` (`cp -a`, after moving the current one aside). Then run `systemctl daemon-reload` and `systemctl enable --now kuang`.

The keys of Matrix and Signal are in the state directory. After an older state is restored, messages that came in between may be impossible to read, and some may be answered again.

An interrupted or failed first install is finished by running the same command again. Once the service runs or has data, that is an update.

## What Kuang connects to

Nothing but what you configure, and none of it through a proxy of the environment. Without an entry here, there is no connection.

| Setting | Host |
|---|---|
| `app.backends`, `app.decision`, `app.memory.embeddings`, `app.transcription` | the one in `base_url`; for `provider = "anthropic"` without one, `api.anthropic.com` |
| `app.search` | the one in `searxng_url`; with `duckduckgo = true` also `api.duckduckgo.com` |
| `auth.oidc` | the issuer, and what that names; this one does follow `HTTPS_PROXY` |
| `app.matrix` | the one in `homeserver`. It makes the connections to other homeservers |
| `app.signal` | by way of `signal-cli`: `chat`, `storage`, `cdn`, `cdn2`, `cdn3`, `cdsi` and `svr2` below `signal.org` |

The tool `fetch_url` also connects to the addresses that the model or a guest gives it, and commands to whatever they like; `[app.tools]` and `[app.sandbox]` turn these off. Without internet, a homeserver and a transcription server in your own network work, and Signal does not.

## Installer variables

Set these in the environment of `sh install.sh`. Every question the installer asks has one, so it runs without a terminal.

| Variable | Effect |
|---|---|
| `KUANG_FORCE=1` | reinstall the same version, or install an older one |
| `KUANG_VERIFY` | unset: verify build provenance if `gh` is installed and signed in; `1`: require it; `0`: skip it. Only an online install verifies |
| `KUANG_PUBLIC_URL` | the address users type; first install |
| `KUANG_BIND` | the listen address, default `127.0.0.1:8080`; first install |
| `KUANG_OWNER` | your username (`app.owner`), required; first install |
| `KUANG_MODEL_URL` | the model server, default `http://127.0.0.1:11434/v1`; first install |
| `KUANG_MODEL` | the model's name, required; first install |
| `KUANG_MODEL_KEY` | the model server's key, kept as a credential and not in the config; first install |
| `KUANG_ASSUME_DEFAULTS=1` | take the defaults without asking, even with a terminal |

Without a terminal the installer takes the defaults. If a required value such as `KUANG_OWNER` is missing, it stops before writing anything.

Type the key at the prompt when you can. A `KUANG_MODEL_KEY=...` on a command line ends up in the shell's history and, with `sudo` or `env`, in the process list. To run unattended, read it from a file only root can read: `KUANG_MODEL_KEY=$(cat /root/model-key)` in root's own shell.

## TLS on an airgapped network

Kuang never terminates TLS itself. By default it listens on `127.0.0.1:8080`, and nginx on the same machine serves https. For plain http instead, see below.

Use either of these:
- A certificate from your local CA. This is best: browsers trust it once the CA is installed on each client.
- A self-signed certificate. Browsers will warn until each client trusts it.

```sh
openssl req -x509 -newkey rsa:3072 -sha256 -days 825 -nodes \
  -keyout /etc/ssl/private/kuang.lan.key -out /etc/ssl/certs/kuang.lan.pem \
  -subj "/CN=kuang.lan" -addext "subjectAltName=DNS:kuang.lan"
```

Keep secrets out of `config.toml`; it is world-readable so the service's dynamic user can read it. Put a secret in a root-only file and hand it to the service as a credential:

```sh
printf '%s' 'the-client-secret' | install -m 0600 /dev/stdin /etc/kuang/oidc-secret
systemctl edit kuang   # add these two lines:
# [Service]
# LoadCredential=oidc-secret:/etc/kuang/oidc-secret
```

and in `config.toml`: `client_secret = "file:///run/credentials/kuang.service/oidc-secret"`.

Then:
1. Copy `nginx.conf` from the bundle (also in `~/.local/share/kuang/` or `/usr/local/share/kuang/`) to `/etc/nginx/conf.d/kuang.conf`. Replace `kuang.example.org` and the certificate paths, then reload nginx.
2. Set the address users type in `/etc/kuang/config.toml`:

   ```toml
   public_url = "https://kuang.lan"
   ```

With `auto_provision = true` under `[auth.oidc]`, everyone who can sign in at the provider gets an account. The owner is known by name, so Kuang then refuses to start until the account named as `app.owner` exists; add it first (see [First start](#first-start)). A sign-in through OIDC is never linked to a local account: an owner who already has one and signs in through OIDC may get a second account, `<name>-2`, which is a guest.

Kuang refuses to start if `public_url` is not https, except for `localhost` or with `allow_plain_http`.

## Plain http on a LAN

Without TLS, passwords and session cookies cross the network unencrypted, the session cookie loses `Secure` and passkeys are off. If that is acceptable on your network, opt in explicitly in `/etc/kuang/config.toml`:

```toml
allow_plain_http = true
public_url = "http://kuang.lan"
```

Keep nginx in front on port 80, or skip it and bind Kuang to the LAN with `bind = "0.0.0.0:8080"` and `public_url = "http://kuang.lan:8080"`.

## Build from source without network

```sh
tar -xzf kuang-<version>-src-vendored.tar.gz
cd kuang-<version>
SQLX_OFFLINE=true cargo build --release --offline --locked -p kuang
```

The archive's `.cargo/config.toml` points Cargo at the bundled `vendor/` directory. Fonts, icons and htmx are already inside the source tree.

## First start

Kuang creates no account on its own. Add the one named as `app.owner`; the command prints its password once and names the data directory it used.

For the system service, run it inside the service's sandbox, so that it uses the service's data directory and user:

```sh
systemd-run --pty --wait -p DynamicUser=yes -p User=kuang -p StateDirectory=kuang \
  /usr/local/bin/kuang --config /etc/kuang/config.toml user add <name> --admin
```

`User=kuang` matters: without it, systemd gives the data directory to another user while the server runs. `sudo kuang user add` would work on root's own data directory, so it refuses and prints this command.

For a user install, `kuang user add <name> --admin` is enough. Leave out `--admin` for other accounts.
