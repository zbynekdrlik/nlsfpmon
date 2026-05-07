# nlsfpmon

Monitors FCS error counters on SFP ports across MikroTik switches.
Fires a webhook every time a counter grows.

See `docs/superpowers/specs/2026-05-07-nlsfpmon-design.md`.

## Deploy on companion.lan

1. Copy binary, config, service unit, and install.sh to `/tmp` on the host.
2. Run `bash /tmp/install.sh`.

CI/CD does this automatically on push to `main`. See `.github/workflows/deploy.yml`.
