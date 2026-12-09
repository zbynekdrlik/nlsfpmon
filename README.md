# nlsfpmon

Monitors MikroTik switches (and optionally a Cudy mesh) and fires a webhook (n8n → Discord) on:

- `fcs_error_grew` — FCS error counter grew on any ethernet port (SFP or copper; a counter reset re-baselines)
- `port_disconnected` / `port_connected` / `port_healthy_after_reconnect` — SFP link changes only (copper ports get no up/down alerts)
- `port_speed_low` — ANY ethernet port (copper or SFP) linked up below its EXPECTED speed:
  a device rule (`expected_speeds.devices`, by MAC — used when that MAC is the only one learned
  on the port, so it follows the device between ports), else a port rule
  (`expected_speeds.ports`, e.g. 10G trunks, a 100M WAN), else `min_link_speed_mbps` (default 1000).
  A device expectation is kept while its MAC ages out of the bridge table until the link drops.
  When device rules exist, a slow link that has no learned MAC yet is reported up to 2 poll
  cycles late (the device behind it may still turn out to be a listed one). Fires on the transition (link came up slow, or rate dropped); ports already
  slow when the daemon starts are listed in the `nlsfpmon_started` summary instead.
  The rate comes from `/interface/ethernet/monitor once`.
- `port_blocked` / `port_unblocked` — a bridge port on any configured switch moved into / out of
  an STP blocking role (`alternate-port` or `backup-port`). Roles come from
  `/interface/bridge/port/print` + `/interface/bridge/port/monitor numbers=<ids> once`; an inactive
  port (no role) keeps its last state. A failing role fetch is logged once per switch (warn) and
  on recovery (info). Fields: `switch`, `port`, `role`, `text`, `timestamp`.
- `mesh_fault` / `mesh_recovered` — a Cudy mesh node (optional `mesh:` config section) is no longer
  / again linked by cable. Rules: the `root` node needs `meshtype` `wired`; a `wired` node needs
  `meshtype` `wired`, `backhaul` `eth` and (when reported) `state` `connected`; a node absent from
  the mesh list is `missing`. Fields: `node`, `observed` (`backhaul wlan0`, `missing`,
  `meshtype auto`, `state …`; `ok` on recovery), `expected`, `meshtype`, `backhaul`, `text`,
  `timestamp`.
- `mesh_unreachable` / `mesh_reachable` — login to or reading the mesh root failed / works again
  (alert on the 2nd failed check in a row, repeated about every hour while it lasts; a failure at startup is in the summary, then repeated). Fields: `error` (unreachable only), `text`,
  `timestamp`.
- `nlsfpmon_started` — one summary after the first poll cycle (includes blocked STP ports and the
  mesh state: one OK line, or the faulty nodes / unreachable antenna)

All checks alert on TRANSITIONS only; what is already wrong at startup is listed in the summary.

### Mesh check (Cudy AP3600)

Strictly read-only. Every `mesh.poll_interval_secs` (default 300, checked at poll-cycle
granularity) the monitor logs in to the mesh root's web UI like a browser
(`GET /cgi-bin/luci` → hidden `_csrf`/`token`/`salt`; `POST /cgi-bin/luci/admin/get_token`;
`POST /cgi-bin/luci/` with `luci_password = sha256hex(sha256hex(password + salt) + token)`; session
in the `sysauth` cookie; always a browser User-Agent, otherwise the UI answers 403) and reads
`GET /cgi-bin/luci/admin/network/mesh/clients`. An expired session is detected (403 / redirect /
login HTML) and re-logged in once. Every check logs one info line (`mesh check`) with all nodes'
`meshtype`/`backhaul`/`state`/status; the raw JSON is logged at debug.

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
