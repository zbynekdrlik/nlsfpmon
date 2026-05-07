#!/usr/bin/env bash
set -euo pipefail

# Run on companion.lan to install the service.
# Assumes binary at /tmp/nlsfpmon and config at /tmp/config.yaml.

USER=nlsfpmon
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
