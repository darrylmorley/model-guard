#!/usr/bin/env bash
# Deploy comfy-guard: move llama-swap to 8081, put the guard on 8080.
#
# READ THIS FILE FIRST. Then run:
#     bash ~/src/comfy-guard/deploy.sh
#
# It will prompt for your sudo password. Each step is echoed so you can see
# where it is. If anything fails, the script stops (set -e) and you can use the
# revert block from the chat to back out.
set -euo pipefail

echo "==> 1/5  Install comfy-guard.service"
sudo install -m 644 -o root -g root \
  /home/darryl/src/comfy-guard/comfy-guard.service \
  /etc/systemd/system/comfy-guard.service

echo "==> 2/5  Move llama-swap to 8081 (main unit + the drop-in that overrides it)"
sudo sed -i 's|--listen 0\.0\.0\.0:8080|--listen 127.0.0.1:8081|' \
  /etc/systemd/system/llama-swap.service \
  /etc/systemd/system/llama-swap.service.d/watch-config.conf

echo "==> 3/5  Reload systemd"
sudo systemctl daemon-reload

echo "==> 4/5  Restart llama-swap (now on 8081), then start the guard on 8080"
sudo systemctl restart llama-swap
sudo systemctl start comfy-guard

echo "==> 5/5  Enable the guard at boot"
sudo systemctl enable comfy-guard

echo
echo "==> Verify"
echo "  Listening on 8080/8081:"
ss -tlnp 2>/dev/null | grep -E ':(8080|8081)\b' | sed 's/^/    /' || echo "    (none found)"
echo "  Guard -> llama-swap (expect HTTP 401, NOT a guard 503):"
curl -s -o /dev/null -w "    HTTP %{http_code}\n" http://127.0.0.1:8080/v1/models
echo "  Service states:"
echo "    comfy-guard: $(systemctl is-active comfy-guard)"
echo "    llama-swap:  $(systemctl is-active llama-swap)"