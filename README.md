# nlsfpmon

Monitors MikroTik switches (and optionally a Cudy mesh) and fires a webhook (n8n → Discord) on:

- `fcs_error_grew` — FCS error counter grew on any ethernet port (SFP or copper, also across a link change or while the link is down; a counter reset re-baselines)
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
- `port_speed_ok` — a port reported slow (alert, or slow in the startup summary) runs at its
  expected speed again, also after an unplug/replug in between. Told once. It is judged
  against the speed in the slow alert while no MAC is learned yet (a 2.5G device back at 1G
  is not OK) and for the rest of that link-up (a second, unlisted MAC does not lower it).
  A device rule on the only MAC, or a learned MAC after a replug, uses that device's speed.
  Known limit: after a replug, a device seen only by an unlisted MAC (a VM) counts as a new
  device, so its speed decides.
- `fcs_error_grew` is not sent for a copper port of a device in `fcs_ignore_devices` (MAC -> name,
  the Cudy mesh antennas, whose links keep counting FCS errors). It follows the device to any
  port: it applies where exactly one listed MAC is learned. A copper link between switches that
  carries several listed devices still alerts; one carrying a single antenna is ignored too.
  SFP ports are never ignored. The growth is logged at INFO. The match is kept while no MAC
  is learned (aged out, MAC table read failed), so a device swapped in between two polls stays
  ignored until its own MAC is learned.
- `port_blocked` / `port_unblocked` — a bridge port on any configured switch moved into / out of
  an STP blocking role (`alternate-port` or `backup-port`). Roles come from
  `/interface/bridge/port/print` + `/interface/bridge/port/monitor numbers=<ids> once`; an inactive
  port (no role) keeps its last state. Fields: `switch`, `port`, `role`, `text`, `timestamp`.
- `switch_unreachable` / `switch_reachable` — a switch cannot be polled (nothing on it is being
  watched) / can be again. When ALL switches fail, one combined message names them all (DNS or the
  monitor's own network); switches that recover in the same cycle share one message too. Port state
  is kept, so what changed during the outage is reported after it. A switch that was unreachable at
  startup lists its SFP ports that are down in the `switch_reachable` text. A switch that reports no
  ethernet ports counts as unreachable. Fields: `switch` (names joined
  by `, ` when combined), `error` (unreachable only), `text`, `timestamp`.
- `stp_unreachable` / `stp_reachable` — the switch answers but its STP roles cannot be read, so
  blocked ports on it are not being watched / are again. No role for any active bridge port counts
  as unreadable; inactive ports have none. Not sent for a switch that is itself
  unreachable. Same fields.
- `rate_unreachable` / `rate_reachable` — the same for the link speeds (slow links are not being
  watched). Only when the read fails, not when one port reports no rate. Same fields.
- `switch_duplicate` / `switch_duplicate_resolved` — two configured switches answer with the same
  RouterOS identity: a DNS name probably points to the wrong switch, so another one is not being
  watched although every poll succeeds. Give every switch its own identity. Both entries stay
  checked. `switch` = the config names; otherwise the same fields.
- `mesh_fault` / `mesh_recovered` — a Cudy mesh node (optional `mesh:` config section) is no longer
  / again linked by cable. Rules: the `root` node needs `meshtype` `wired`; a `wired` node needs
  `meshtype` `wired`, `backhaul` `eth` and `state` `connected`; a node absent from the mesh list is
  `missing`. A faulty node alerts again when its fault changes (e.g. from `meshtype auto` to
  `missing`; not for another WiFi band, nor for the connection state next to another fault). Fields: `node`, `observed` (`backhaul wlan0`, `missing`,
  `meshtype auto, backhaul 5G WiFi`, `state …`; `ok` on recovery), `expected`, `meshtype`, `backhaul`, `text`,
  `timestamp`.
- `mesh_unreachable` / `mesh_reachable` — login to or reading the mesh root failed / works again.
  An answer that does not list the root itself is incomplete and counts as failed. Fields: `error` (unreachable only), `text`,
  `timestamp`.
- `nlsfpmon_started` — one summary after the first poll cycle (includes unreachable and duplicate
  switches, blocked STP ports and the mesh state: one OK line, or the faulty nodes / unreachable
  antenna)

Faults alert on TRANSITIONS only; what is already wrong at startup is listed in the summary.

"Cannot watch" alerts (`switch_unreachable`, `stp_unreachable`, `rate_unreachable`,
`switch_duplicate`, `mesh_unreachable`) share one set of rules: sent on the 2nd failed check in a
row, repeated about every hour but told at most 3 times per outage (#26; the last one says so), then
one recovery message after 2 good checks in a row
saying how long it lasted (also when the alert itself could not be delivered). Against flapping, a
new outage is told at the earliest 15 minutes after the previous alert for the same target; one that
ends before that is not told. After 3 outages told in the last 24 hours, a new one is told only once
it has lasted an hour. A failure at startup is in the summary (the first of the 3), then repeated
hourly. When a switch comes back and another one that went down with it (within 5 minutes) does not,
the missing one is told again after 15 minutes, up to 3 times; one that has been away for longer
stays silent.

All other alerts share one limit (`src/repeat_limit.rs`), counted per thing (link, FCS, speed, STP
role of a port; a mesh node): the same message is told 3 times (another rate, device or mesh fault
is another message; the WiFi band is not). After that a repeat of what was last told is dropped, and a changed state is told
when it was true on every check for an hour (one failed poll does not count), or once a day for something that keeps changing. A day
without any alert about that thing starts afresh. The counters are in memory, so a restart of the
monitor starts afresh too. The optional field `note` says that a message is the last one for now, or
how many were held back; the log has them all (`told often enough`).

A slow link on which no MAC is learned is told only after 5 more polls: a PC that boots or sleeps keeps
its link at 10Mbps for a while.

### Delivery

Only a 2xx answer counts as delivered. After anything else (4xx, 5xx, redirect, timeout) the alert
or summary is sent again on the next check for as long as the condition lasts. A lost link, blocked
port or mesh fault that ended before it could be delivered is told by its recovery event; a slow link
that ended is only in the log. Failed posts may cost
about 15-25 s per poll cycle; after that the rest wait for the next cycle, so a hanging webhook does
not stop the polling. An undelivered alert is logged once (warn), then hourly.

### Mesh check (Cudy AP3600)

Strictly read-only. Every `mesh.poll_interval_secs` (default 300, checked at poll-cycle
granularity) the monitor logs in to the mesh root's web UI like a browser
(`GET /cgi-bin/luci` → hidden `_csrf`/`token`/`salt`; `POST /cgi-bin/luci/admin/get_token`;
`POST /cgi-bin/luci/` with `luci_password = sha256hex(sha256hex(password + salt) + token)`; session
in the `sysauth` cookie; always a browser User-Agent, otherwise the UI answers 403) and reads
`GET /cgi-bin/luci/admin/network/mesh/clients`. An expired session is detected (403 / redirect /
login HTML) and re-logged in once; any other failed read makes the next check log in afresh. Every check logs one info line (`mesh check`) with all nodes'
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
