#!/usr/bin/env bash
set -euo pipefail

# Run on companion.lan to install the service.
# Assumes binary at /tmp/nlsfpmon and config at /tmp/config.yaml.

USER=nlsfpmon

# Never overwrite the live config with an empty/invalid one (issue #7: a missing
# NLSFPMON_CONFIG_YAML secret wiped /etc/nlsfpmon/config.yaml and stopped the service).
if [ ! -s /tmp/config.yaml ] || ! grep -q '^webhook_url:' /tmp/config.yaml || ! grep -q '^switches:' /tmp/config.yaml; then
    echo "ERROR: /tmp/config.yaml is empty or missing webhook_url/switches; refusing to install" >&2
    exit 1
fi
SERVICE=/etc/systemd/system/nlsfpmon.service

if ! id -u "$USER" >/dev/null 2>&1; then
    sudo useradd --system --no-create-home --shell /usr/sbin/nologin "$USER"
fi

sudo install -m 0755 /tmp/nlsfpmon /usr/local/bin/nlsfpmon
sudo install -d -o "$USER" -g "$USER" -m 0750 /etc/nlsfpmon
sudo install -o "$USER" -g "$USER" -m 0600 /tmp/config.yaml /etc/nlsfpmon/config.yaml
sudo install -m 0644 /tmp/nlsfpmon.service "$SERVICE"
sudo systemctl daemon-reload
sudo systemctl enable nlsfpmon
sudo systemctl restart nlsfpmon
sudo systemctl is-active nlsfpmon
