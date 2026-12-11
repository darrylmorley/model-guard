#!/usr/bin/env bash
# Deploy model-guard: move llama-swap to 8081, put the guard on 8080.
#
# READ THIS FILE FIRST. Then run:
#     bash ~/src/model-guard/deploy.sh
#
# It will prompt for your sudo password. Each step is echoed so you can see
# where it is. If anything fails, the script stops (set -e).
#
# The unit file in this repo is a template: __USER__ and __HOME__ are
# substituted below. Override the defaults with environment variables if your
# setup differs, e.g.:
#     GUARD_USER=llm GUARD_HOME=/opt/model-guard bash deploy.sh
set -euo pipefail

GUARD_USER="${GUARD_USER:-$(id -un)}"
GUARD_HOME="${GUARD_HOME:-$HOME}"
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "==> 1/5  Install model-guard.service (user=$GUARD_USER home=$GUARD_HOME)"
sed -e "s|__USER__|$GUARD_USER|g" -e "s|__HOME__|$GUARD_HOME|g" \
  "$REPO_DIR/model-guard.service" | sudo tee /etc/systemd/system/model-guard.service > /dev/null
sudo chown root:root /etc/systemd/system/model-guard.service
sudo chmod 644 /etc/systemd/system/model-guard.service

echo "==> 2/5  Move llama-swap to 8081 (main unit + the drop-in that overrides it)"
sudo sed -i 's|--listen 0\.0\.0\.0:8080|--listen 127\.0\.0\.1:8081|' \
  /etc/systemd/system/llama-swap.service \
  /etc/systemd/system/llama-swap.service.d/watch-config.conf

echo "==> 3/5  Reload systemd"
sudo systemctl daemon-reload

echo "==> 4/5  Restart llama-swap (now on 8081), then start the guard on 8080"
sudo systemctl restart llama-swap
sudo systemctl start model-guard

echo "==> 5/5  Enable the guard at boot"
sudo systemctl enable model-guard

echo
echo "==> Verify"
echo "  Listening on 8080/8081:"
ss -tlnp 2>/dev/null | grep -E ':(8080|8081)\b' | sed 's/^/    /' || echo "    (none found)"
echo "  Guard -> llama-swap (expect HTTP 401, NOT a guard 503):"
curl -s -o /dev/null -w "    HTTP %{http_code}\n" http://127.0.0.1:8080/v1/models
echo "  Service states:"
echo "    model-guard: $(systemctl is-active model-guard)"
echo "    llama-swap:  $(systemctl is-active llama-swap)"