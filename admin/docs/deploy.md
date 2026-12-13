# Deploying the admin console

`.github/workflows/deploy-admin.yml` deploys `admin/` on every push to `main`
that touches it. The server runs soli-proxy, with sites under `~/sites` and
the routing file at `~/proxy.conf`, like the other Soli apps.

This repository is **public**. Nothing in it names the server, its user or a
key, and the CI key can do one thing only. The `command=` in its
`authorized_keys` entry runs the deploy whatever the client asks, with no
shell, no port forwarding and no pty. If the key leaks, it can redeploy public
code from `main` and nothing else. The workflow runs on GitHub-hosted runners
only, and never on pull requests.

The deploy:

1. The forced command pulls a sparse clone of this repository that holds
   `admin/` only.
2. `admin/bin/deploy` resolves the exact Soli version pinned in
   `admin/soli.toml` before syncing. The server launcher must support exact
   pins. The deploy user needs a writable runtime cache and access to GitHub
   releases on first use. The system interpreter stays unchanged.
   The script then rsyncs `admin/` into the site folder.
   It leaves out `.env*`, `app.infos`, `sessions/`, `storage/` (the passkeys)
   and the proxy's files.
3. `admin/bin/deploy` runs `soli-proxy deploy`, then `soli-proxy restart`, and
   prints `deployed <commit>`.
4. The workflow checks that `https://db.solisoft.net/up` answers 200.

## One-time setup on the server

1. Make a sparse, blob-less clone that holds `admin/` only:

   ```bash
   git clone --filter=blob:none --sparse https://github.com/solisoft/solidb.git ~/src/solidb-admin
   git -C ~/src/solidb-admin sparse-checkout set admin
   ```

2. Create the site folder `~/sites/db.solisoft.net` with an `app.infos`:

   ```toml
   name = "db.solisoft.net"
   domain = "db.solisoft.net"
   start_script = "soli serve . --port $PORT --workers $WORKERS --strict-port"
   workers = 1
   health_check = "/up"
   graceful_timeout = 30
   user = "rocky"
   group = "rocky"
   ```

   Add an `.env` (mode 600) next to it. `.env.example` lists the keys.
   Production needs:

   - `SOLIDB_HOST`, `SOLIDB_USERNAME`, `SOLIDB_PASSWORD`: the SoliDB this
     console administers.
   - `SOLI_HTTP_ALLOW_HOSTS=127.0.0.1`, when that SoliDB is on loopback (Soli's
     HTTP client refuses loopback otherwise). Prefer it to
     `SOLI_DEV_ALLOW_SSRF`, which opens every private address.
   - `SOLI_APP_HOSTS=db.solisoft.net`: the CSRF origin check, and the passkeys'
     relying party.
   - `ADMIN_UI_PASSWORD`: the first sign-in, which registers the first passkey.
     Then set `ADMIN_UI_PASSKEYS_ONLY=1`.
   - `SOLI_SESSION_DRIVER=disk` and `SOLI_FORCE_SECURE_COOKIES=1`.
   - `SOLI_SESSION_SECRET`: at least 32 characters (`openssl rand -hex 32`).
     A production boot refuses to start without it.
   - `SOLI_TRUST_PROXY=1` and `SOLI_TRUSTED_PROXIES=127.0.0.1,::1`. Sign-in
     allows ten failed attempts per client address in fifteen minutes
     (`AdminAuth.login_limiter`). Behind soli-proxy, the TCP peer is the proxy
     for every visitor, so without these settings everyone shares one budget,
     and ten wrong passwords from anyone close the form for all.

   Without `ADMIN_UI_PASSWORD` or a passkey, the console answers 503: it fails
   closed.

3. Run the first deploy by hand: `~/src/solidb-admin/admin/bin/deploy`.

## The CI key

1. Generate the key locally, with no passphrase (it only ever lives in GitHub):

   ```bash
   ssh-keygen -t ed25519 -N "" -C "github-actions solidb admin deploy" -f ./admin_ci_deploy
   ```

2. On the server, append one line to `~/.ssh/authorized_keys`, with the content
   of `admin_ci_deploy.pub` at the end:

   ```
   command="cd ~/src/solidb-admin && git pull --ff-only -q && exec admin/bin/deploy",no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty ssh-ed25519 AAAA... github-actions solidb admin deploy
   ```

3. Store the secrets in the repository. `SSH_KNOWN_HOSTS` already exists and is
   shared with the docs site deploy, which goes to the same server.

   ```bash
   gh secret set ADMIN_DEPLOY_SSH_KEY < ./admin_ci_deploy
   gh secret set ADMIN_DEPLOY_TARGET --body "<user>@<host>"
   ```

4. Delete the local copy: `rm ./admin_ci_deploy ./admin_ci_deploy.pub`.

Optionally, add required reviewers to the `admin` environment in the repository
settings, to approve each deploy by hand.

## By hand

```bash
ssh <user>@<host> 'cd ~/src/solidb-admin && git pull --ff-only && admin/bin/deploy'
```
