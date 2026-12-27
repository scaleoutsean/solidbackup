# Backup Browser

A read-only browser for Rustic snapshots. It opens the repository with
`rustic_core`; the browser never receives repository credentials. It does not
initialize, modify, maintain, or restore a repository on the server.

## Local use

Install Docker Compose. From the repository root, run:

```sh
docker compose -f browser/compose.yaml up --build -d
```

Open <http://127.0.0.1:8080/> on the Docker host. The service is intentionally
unauthenticated on that loopback address: only run it on a trusted host.
Other local users and processes can access backup data through it. Do not
publish its container port or attach untrusted containers to its network.

The default Compose service loads the root `.env.rustic`. To choose another
Compose-format env file, set `BROWSER_ENV_FILE` in the shell before starting;
relative paths are relative to `browser/`:

```sh
BROWSER_ENV_FILE=../config/browser.env docker compose -f browser/compose.yaml up --build -d
```

Use the same S3 settings as Rustic, for example `RUSTIC_REPOSITORY=opendal:s3`,
`RUSTIC_REPO_OPT_ENDPOINT`, `RUSTIC_REPO_OPT_BUCKET`, `RUSTIC_REPO_OPT_ROOT`,
`RUSTIC_REPO_OPT_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and
`RUSTIC_PASSWORD`. `RUSTIC_S3_ENDPOINT`, `RUSTIC_S3_BUCKET`, `RUSTIC_S3_ROOT`
and `AWS_REGION` are also accepted. Explicit `RUSTIC_REPO_OPT_*` settings
take precedence. AWS session tokens are supported. Environment files are
not shell scripts; Compose interpolates `$` in unquoted and double-quoted
values. Follow [Compose's env-file syntax](https://docs.docker.com/compose/how-tos/environment-variables/variable-interpolation/#env-file-syntax),
especially for passwords containing `$`. Compose `--env-file` sets
interpolation variables; it does not replace the service's `env_file`.

Use dedicated S3 credentials limited to listing the bucket prefix and reading
its objects. Never make the bucket public. Docker environment variables are
visible to users with Docker access. To supply the repository password from a
file instead, add the optional secrets override:

```sh
export BROWSER_PASSWORD_FILE=/absolute/path/to/repository-password
docker compose -f browser/compose.yaml -f browser/compose.password.yaml up --build -d
```

The override clears `RUSTIC_PASSWORD` in the container and sets
`RUSTIC_PASSWORD_FILE` to `/run/secrets/rustic_password`. Docker Compose
file-backed secrets retain host file permissions; ensure the container's
unprivileged UID 10001 can read the file without making it publicly readable.
Secure the original env file and S3 credentials as well.

## Optional remote access with Caddy

Use this only on a trusted management network. The following override exposes
ports 80 and 443 for Caddy, which provides HTTPS and HTTP Basic authentication.
It requires a DNS name pointing to the host and a certificate Caddy can obtain;
see [Caddy's automatic HTTPS documentation](https://caddyserver.com/docs/automatic-https).
Restrict access with a firewall or VPN as appropriate.

Generate a password hash interactively:

```sh
docker run --rm -it caddy:2 caddy hash-password
```

Create `browser/caddy-auth.conf` with one line containing a username and the
generated hash, separated by whitespace. Restrict its permissions, for example
`chmod 600 browser/caddy-auth.conf`. This file is ignored by Git and excluded
from the build context. Store only the hash, never the plaintext password.

```sh
export CADDY_DOMAIN=backup-browser.example.com
docker compose -f browser/compose.yaml -f browser/compose.caddy.yaml up --build -d
```

Include `-f browser/compose.password.yaml` as well when using the password
file. For an alternate Caddy auth file set `CADDY_AUTH_FILE`; Compose resolves
relative paths from `browser/`. Caddy persists certificates in Docker volumes.
The host's loopback port remains available without Caddy authentication, so the
host itself must remain trusted. Use separate credentials per operator where
possible and protect the Caddy auth file and Docker daemon.

## Operation and limitations

Select a snapshot, then navigate its backed-up filesystem. Times in the file
table are shown in the browser's local time; the header shows both local and
UTC clocks. Theme selection is saved in browser local storage.

Directories are scanned before confirmation. The size is the sum of logical
file sizes, not the compressed archive or S3 transfer size. Large scans can be
slow. Directory downloads stream a `.tar.gz` containing the directory's
contents, not the enclosing directory. Regular files, directories, and
symlinks are supported; a directory containing a device, FIFO, or socket is
rejected. Symlink targets are preserved and may point outside the archive:
inspect archives before extracting. Extended attributes, ACLs, hard-link
relationships and sparse-file layout are not preserved. Non-UTF-8 names are
shown but cannot be selected individually; they are retained in a parent
directory archive. Image backups are downloadable files, not browsable disk
images.

Keep pruning and other destructive maintenance outside browser use. A snapshot
or pack removed during a download may interrupt it; check the browser's
download status and server logs, and do not use incomplete downloads. The
application cannot reliably signal a later streaming failure as a new HTTP
error after response headers have been sent.

Rustic's repository configuration does not record when maintenance last ran or
when it is scheduled. Both fields show **Unavailable** by default. An operator
may set `BROWSER_LAST_MAINTENANCE` and `BROWSER_NEXT_MAINTENANCE` to
timezone-qualified ISO 8601 timestamps in the service env file. These are
operator-supplied labels, not observed status or a scheduler; update them after
maintenance changes and recreate the container. The browser does not verify
them.

To stop the local service, use `docker compose -f browser/compose.yaml down`.
For Caddy, include its override in the same command. Do not use `down -v`
unless you intentionally want to delete Caddy's stored certificates.
