# nlsfpmon

Monitors FCS error counters on SFP ports across MikroTik switches.
Fires a webhook every time a counter grows.

See `docs/superpowers/specs/2026-05-07-nlsfpmon-design.md`.

## Deploy on companion.lan

### Manual

1. Copy binary, config, service unit, and `install.sh` to `/tmp` on the host.
2. Run `bash /tmp/install.sh`.

### Automated (GitHub Actions)

CI deploys on every push to `main`. The workflow:

1. Builds the release binary on a GitHub-hosted Ubuntu runner.
2. Hands the artifact to a self-hosted runner labeled `companion` running on `companion.lan`.
3. Self-hosted runner stages files in `/tmp/`, runs `install.sh`, and verifies `systemctl is-active nlsfpmon`.

### Prerequisites for the self-hosted runner

On `companion.lan`, install GitHub Actions runner with labels `self-hosted,companion`. The runner user needs `sudo NOPASSWD` for exactly the commands `install.sh` invokes — narrow the allowlist to the specific binaries and arguments rather than allowing the whole binary:

```
# /etc/sudoers.d/nlsfpmon-runner
<runner-user> ALL=(root) NOPASSWD: \
  /usr/sbin/useradd --system --no-create-home --shell /usr/sbin/nologin nlsfpmon, \
  /usr/bin/install -m 0755 /tmp/nlsfpmon /usr/local/bin/nlsfpmon, \
  /usr/bin/install -d -o nlsfpmon -g nlsfpmon -m 0750 /etc/nlsfpmon, \
  /usr/bin/install -o nlsfpmon -g nlsfpmon -m 0600 /tmp/config.yaml /etc/nlsfpmon/config.yaml, \
  /usr/bin/install -m 0644 /tmp/nlsfpmon.service /etc/systemd/system/nlsfpmon.service, \
  /bin/systemctl daemon-reload, \
  /bin/systemctl enable nlsfpmon, \
  /bin/systemctl restart nlsfpmon, \
  /bin/systemctl is-active nlsfpmon
```

Required GitHub repo secret:

- `NLSFPMON_CONFIG_YAML` — full contents of `config.yaml` (webhook URL + switch list with passwords).

Required GitHub repo variable:

- `COVERAGE_THRESHOLD` (optional, default `60`).
