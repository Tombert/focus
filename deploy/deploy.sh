#!/usr/bin/env bash
# Build the PWA with nix, bake it into an Apache+WebDAV image on the (arm64) server, import it
# into k3s, roll out, and route the Cloudflare tunnel hostname to Traefik.
# Usage: deploy/deploy.sh      settings in deploy/.deploy.env (gitignored; see deploy/deploy.env.example)
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f deploy/.deploy.env ] && . deploy/.deploy.env
: "${HOST:?set HOST (ssh target, e.g. user@server) in deploy/.deploy.env}"
: "${DOMAIN:?set DOMAIN (public hostname) in deploy/.deploy.env}"
: "${TUNNEL:?set TUNNEL (cloudflared tunnel name) in deploy/.deploy.env}"
DAV_USER=${DAV_USER:-focus}
TAG=$(git rev-parse --short HEAD)
[ -z "$(git status --porcelain -- crates web scripts deploy flake.nix Cargo.lock)" ] || TAG="$TAG-dirty-$(date +%s)"
CRED=deploy/.dav-credentials
SSH_CTL=$(mktemp -d); STAGE=$(mktemp -d)
trap 'rm -rf "$SSH_CTL" "$STAGE"' EXIT
SSH_OPTS="-o ControlMaster=auto -o ControlPath=$SSH_CTL/%C -o ControlPersist=120 -o ConnectionAttempts=4 -o ConnectTimeout=15"
ssh() { command ssh $SSH_OPTS "$@"; }

echo "==> nix build ($TAG)"
SITE=$(nix build --no-link --print-out-paths)
cp -r "$SITE" "$STAGE/site"; chmod -R u+w "$STAGE/site"
cp deploy/Dockerfile deploy/httpd.conf "$STAGE/"

echo "==> building image on $HOST"
ssh "$HOST" 'mkdir -p ~/focus-src'
rsync -az --delete -e "ssh $SSH_OPTS" "$STAGE/" "$HOST:focus-src/"
ssh "$HOST" "cd ~/focus-src && docker build -q -t focus:$TAG . >/dev/null && docker save focus:$TAG | sudo k3s ctr images import - >/dev/null"

echo "==> credentials"
if [ ! -f "$CRED" ]; then
  ( umask 077; printf '%s\n%s\n' "$DAV_USER" "$(head -c 24 /dev/urandom | base64 | tr -d '/+=' )" > "$CRED" )
  echo "    generated $CRED"
fi
{ read -r U; read -r P; } < "$CRED"
ssh "$HOST" sudo kubectl apply -f - >/dev/null < <(sed "s/__TAG__/$TAG/g; s/__HOST__/$DOMAIN/g" deploy/k8s/focus.yaml | awk '/^---/{exit} {print}')
# htpasswd hash made inside the image; the password travels over stdin only.
HT=$(printf '%s' "$P" | ssh "$HOST" "docker run --rm -i focus:$TAG htpasswd -niB '$U'")
printf '%s\n' "$HT" | ssh "$HOST" "sudo kubectl -n focus create secret generic focus-htpasswd --from-file=htpasswd=/dev/stdin --dry-run=client -o yaml | sudo kubectl apply -f - >/dev/null"

echo "==> applying workload"
sed "s/__TAG__/$TAG/g; s/__HOST__/$DOMAIN/g" deploy/k8s/focus.yaml | ssh "$HOST" sudo kubectl apply -f -
ssh "$HOST" "sudo kubectl -n focus rollout status deployment/focus --timeout=120s"

echo "==> cloudflare tunnel ($TUNNEL → $DOMAIN)"
ssh "$HOST" bash -s -- "$DOMAIN" "$TUNNEL" <<'REMOTE'
set -euo pipefail
DOMAIN=$1; TUNNEL=$2; CFG=/etc/cloudflared/config.yml
if ! sudo grep -q "hostname: $DOMAIN\$" "$CFG"; then
  sudo cp "$CFG" "$CFG.bak.$(date +%Y%m%d%H%M%S)"
  # Insert before the catch-all rule; Traefik routes by Host.
  sudo sed -i "s|^  - service: http_status:404|  - hostname: $DOMAIN\n    service: http://localhost:80\n  - service: http_status:404|" "$CFG"
  sudo cloudflared --config "$CFG" tunnel ingress validate >/dev/null
  sudo systemctl restart cloudflared
  echo "    added $DOMAIN to $CFG and restarted cloudflared"
fi
cloudflared tunnel route dns "$TUNNEL" "$DOMAIN" 2>&1 | grep -vE "outdated|WRN" || true
REMOTE

echo "==> pruning old images"
ssh "$HOST" "docker images --format '{{.Repository}}:{{.Tag}}' | grep '^focus:' | grep -v ':$TAG\$' | xargs -r docker rmi -f >/dev/null || true
  sudo k3s ctr images ls -q | grep '/focus:' | grep -v ':$TAG\$' | xargs -r -n1 sudo k3s ctr images rm >/dev/null 2>&1 || true"
echo "==> deployed https://$DOMAIN  (WebDAV: https://$DOMAIN/dav/, login in $CRED)"
