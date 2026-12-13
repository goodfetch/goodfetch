#!/usr/bin/env bash
# The online copy's deploy (#168; ADR 0032), which the `proving ground online`
# workflow runs from a release tag under the protected `proving-ground-online`
# environment once the owner approved it; README.md says what it needs.
#
#   deploy.sh <the built goodfetch-proving-ground binary>
#
# It ships the binary, online.toml, Anubis and cloudflared (pinned, checked
# by SHA-256), their systemd units and the secrets online.toml names, read
# from the environment's secrets under the same names, to the host over SSH,
# restarts the services and checks the copy answers. With a `[botid]`
# section, it also deploys botid/ to Vercel with the copy's origin and the
# edge's secret. Every secret goes to a file of mode 600 on the host, never
# to the log.
set -euo pipefail

CLOUDFLARED_VERSION=2026.12.0
CLOUDFLARED_SHA256=55a73f40dfac9bee4a3bde83d8e8ff9364ba35816c4921adca949dc4fb9ba3ef
ANUBIS_VERSION=1.29.0
ANUBIS_SHA256=c61c51446172c246a561f454be393c5652097151162fe7a383db9ce66ab2f205
GOAWAY_VERSION=0.7.0
XCADDY_VERSION=0.4.5
CORAZA_CADDY_VERSION=v2.6.2
OWASP_CRS_VERSION=4.31.0
OWASP_CRS_SHA256=70e8c32ea5b57962a9081c74b738a498dcd299b1fc32099de6444b8ca5cdd8f5
CERBERUS_VERSION=v0.5.0
CADDY_DEFENDER_VERSION=v0.10.2
VERCEL_VERSION=65.12.1
WRANGLER_VERSION=4.20.0

binary=${1:?usage: deploy.sh <the built goodfetch-proving-ground binary>}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
config=$here/online.toml

fail() {
  echo "deploy.sh: $*" >&2
  exit 1
}

# Whether online.toml has the section `name`.
has_section() {
  grep -qx "\[$1\]" "$config"
}

# The `key` value of online.toml's section `name`, if it names one.
section_value() {
  awk -v section="[$1]" -v key="$2" '
    /^\[/ { inside = ($0 == section) }
    inside && $1 == key { gsub(/"/, "", $3); print $3 }
  ' "$config"
}

# The `secret_env` of online.toml's section `name`, if it names one.
section_secret() {
  section_value "$1" secret_env
}

# The value of the secret `name`, refused when empty or when it holds a
# character a systemd environment file would read otherwise.
secret() {
  local value=${!1:-}
  [[ -n $value ]] || fail "the secret $1 is not set in the environment"
  [[ $value =~ ^[A-Za-z0-9._~+/=-]+$ ]] || fail "the secret $1 holds a character outside [A-Za-z0-9._~+/=-]"
  printf '%s' "$value"
}

origin=$(awk -F' = ' '/^\[/ { exit } $1 == "origin" { gsub(/"/, "", $2); print $2 }' "$config")
[[ $origin == https://* ]] || fail "online.toml names no https origin"
host=${PROVING_GROUND_DEPLOY_HOST:?the deploy host, user@host, is not set}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root
opt=$root/opt/goodfetch-proving-ground
etc=$root/etc/goodfetch-proving-ground
units=$root/etc/systemd/system
install -d "$opt" "$units"
install -d -m 700 "$etc"

# The copy, its configuration and its secrets.
install -m 755 "$binary" "$opt/goodfetch-proving-ground"
install -m 644 "$config" "$here/cloudflared.yml" "$opt/"
services=(goodfetch-proving-ground.service goodfetch-cloudflared.service)
(
  umask 077
  awk '$1 == "secret_env" { gsub(/"/, "", $3); print $3 }' "$config" | while read -r name; do
    value=$(secret "$name")
    printf '%s=%s\n' "$name" "$value"
  done >"$etc/online.env"
)

# The tunnel, its ID read from its credentials.
(
  umask 077
  printf '%s' "${PROVING_GROUND_TUNNEL_CREDENTIALS:?the tunnel credentials are not set}" >"$etc/tunnel.json"
  tunnel_id=$(jq -er '.TunnelID' "$etc/tunnel.json") || fail "the tunnel's credentials name no TunnelID"
  printf 'PROVING_GROUND_TUNNEL_ID=%s\n' "$tunnel_id" >"$etc/cloudflared.env"
)
curl -fsSL -o "$work/cloudflared" \
  "https://github.com/cloudflare/cloudflared/releases/download/$CLOUDFLARED_VERSION/cloudflared-linux-amd64"
echo "$CLOUDFLARED_SHA256  $work/cloudflared" | sha256sum --check --quiet
install -m 755 "$work/cloudflared" "$opt/cloudflared"

# Anubis v1.29.0, signing with the key the copy verifies its cookie with, and
# loading path-routed PoW / metarefresh / preact challenge policies.
if has_section anubis || has_section anubis_metarefresh || has_section anubis_preact; then
  anubis_section=anubis
  has_section anubis || anubis_section=anubis_metarefresh
  has_section "$anubis_section" || anubis_section=anubis_preact
  anubis_key=$(secret "$(section_secret "$anubis_section")")
  anubis_alg=$(section_value "$anubis_section" algorithm)
  (
    umask 077
    if [[ $anubis_alg == ed25519 || $anubis_alg == eddsa ]]; then
      printf 'ED25519_PRIVATE_KEY_HEX=%s\n' "$anubis_key" >"$etc/anubis.env"
    else
      printf 'HS512_SECRET=%s\n' "$anubis_key" >"$etc/anubis.env"
    fi
  )
  install -m 644 "$here/anubis-policies.yaml" "$opt/"
  curl -fsSL -o "$work/anubis.tar.gz" \
    "https://github.com/TecharoHQ/anubis/releases/download/v$ANUBIS_VERSION/anubis-$ANUBIS_VERSION-linux-amd64.tar.gz"
  echo "$ANUBIS_SHA256  $work/anubis.tar.gz" | sha256sum --check --quiet
  tar -xzf "$work/anubis.tar.gz" -C "$work"
  install -m 755 "$work/anubis-$ANUBIS_VERSION-linux-amd64/bin/anubis" "$opt/anubis"
  services+=(goodfetch-anubis.service)
fi

# Optional loopback Cap parity service when `[cap]` sets `mode = "loopback"`.
cap_mode=$(section_value cap mode || true)
if has_section cap && [[ $cap_mode == loopback ]]; then
  cap_secret=$(secret "$(section_secret cap)")
  (
    umask 077
    printf 'PROVING_GROUND_CAP_SECRET=%s\n' "$cap_secret" >"$etc/cap.env"
  )
  services+=(goodfetch-cap.service)
fi

# Shared `[edge]` secret file for loopback reverse proxies (`go-away`, `xcaddy`).
needs_edge_env=false
if has_section goaway || has_section coraza || has_section cerberus || has_section caddy_defender; then
  needs_edge_env=true
fi
if [[ $needs_edge_env == true ]]; then
  edge_secret_for_proxy=$(secret "$(section_secret edge)")
  (
    umask 077
    printf 'PROVING_GROUND_EDGE_SECRET=%s\n' "$edge_secret_for_proxy" >"$etc/edge.env"
  )
fi

# GoAway v0.7.0 (built statically in the workflow at pinned tag v0.7.0).
if has_section goaway; then
  goaway_bin=${PROVING_GROUND_GOAWAY_BIN:-}
  [[ -n $goaway_bin && -x $goaway_bin ]] || fail "PROVING_GROUND_GOAWAY_BIN is unset or not executable (expected pinned go-away v$GOAWAY_VERSION)"
  install -m 755 "$goaway_bin" "$opt/go-away"
  install -m 644 "$here/goaway-policy.yaml" "$opt/"
  services+=(goodfetch-goaway.service)
fi

# Single compiled xcaddy binary (`coraza-caddy` + OWASP CRS + `cerberus` + `caddy-defender`).
if has_section coraza || has_section cerberus || has_section caddy_defender; then
  xcaddy_bin=${PROVING_GROUND_XCADDY_BIN:-}
  [[ -n $xcaddy_bin && -x $xcaddy_bin ]] || fail "PROVING_GROUND_XCADDY_BIN is unset or not executable (expected xcaddy $XCADDY_VERSION with coraza-caddy $CORAZA_CADDY_VERSION, cerberus $CERBERUS_VERSION, caddy-defender $CADDY_DEFENDER_VERSION)"
  install -m 755 "$xcaddy_bin" "$opt/xcaddy"
  install -m 644 "$here/Caddyfile" "$opt/"
  curl -fsSL -o "$work/owasp-crs.tar.gz" \
    "https://github.com/coreruleset/coreruleset/releases/download/v$OWASP_CRS_VERSION/coreruleset-$OWASP_CRS_VERSION-minimal.tar.gz"
  echo "$OWASP_CRS_SHA256  $work/owasp-crs.tar.gz" | sha256sum --check --quiet
  mkdir -p "$opt/owasp-crs"
  tar -xzf "$work/owasp-crs.tar.gz" -C "$opt/owasp-crs" --strip-components=1
  if [[ ! -f "$opt/owasp-crs/crs-setup.conf" && -f "$opt/owasp-crs/crs-setup.conf.example" ]]; then
    cp "$opt/owasp-crs/crs-setup.conf.example" "$opt/owasp-crs/crs-setup.conf"
  fi
  services+=(goodfetch-xcaddy.service)
fi
for service in "${services[@]}"; do
  install -m 644 "$here/$service" "$units/"
done

# The host: what the archive holds replaces what was there, the services
# restart, and a service no longer configured stops.
known_hosts=$work/known_hosts
key=$work/key
printf '%s\n' "${PROVING_GROUND_DEPLOY_KNOWN_HOSTS:?the known_hosts line of the deploy host is not set}" >"$known_hosts"
(
  umask 077
  printf '%s\n' "${PROVING_GROUND_DEPLOY_SSH_KEY:?the deploy key is not set}" >"$key"
)
ssh_options=(-i "$key" -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$known_hosts")
tar -C "$root" --owner=0 --group=0 -czf - \
  opt/goodfetch-proving-ground etc/goodfetch-proving-ground "${services[@]/#/etc/systemd/system/}" |
  ssh "${ssh_options[@]}" "$host" 'umask 077 && cat >/var/tmp/goodfetch-proving-ground.tar.gz'
vendor=$(awk '/^\[/ { gsub(/[][]/, ""); if ($0 != "edge") { print; exit } }' "$config")
ssh "${ssh_options[@]}" "$host" bash -s -- /var/tmp/goodfetch-proving-ground.tar.gz "$vendor" "${services[@]}" <<'REMOTE'
set -euo pipefail
archive=$1
vendor=$2
shift 2
rm -rf /etc/goodfetch-proving-ground
tar -xzf "$archive" -C / --no-overwrite-dir
rm "$archive"
for optional_unit in goodfetch-anubis.service goodfetch-cap.service goodfetch-goaway.service goodfetch-xcaddy.service; do
  if [[ ! " $* " =~ " $optional_unit " && -e "/etc/systemd/system/$optional_unit" ]]; then
    systemctl disable --now "$optional_unit"
    rm "/etc/systemd/system/$optional_unit"
  fi
done
systemctl daemon-reload
systemctl enable "$@"
systemctl restart "$@"
for _ in $(seq 30); do
  if curl -fsS -o /dev/null -H 'Host: challenges.test' "http://127.0.0.1:8920/$vendor"; then
    exit 0
  fi
  sleep 1
done
systemctl status --no-pager "$@" >&2
echo "the copy does not answer /$vendor" >&2
exit 1
REMOTE

# Cap (`capd@4.0.23`) on Cloudflare Workers Free (`workerd`, $0) by default.
if has_section cap && [[ $cap_mode != loopback ]]; then
  : "${CLOUDFLARE_API_TOKEN:?} ${CLOUDFLARE_ACCOUNT_ID:?}"
  cap_secret=$(secret "$(section_secret cap)")
  (
    cd "$here/cap"
    npx --yes "wrangler@$WRANGLER_VERSION" deploy
    printf '%s' "$cap_secret" | npx --yes "wrangler@$WRANGLER_VERSION" secret put PROVING_GROUND_CAP_SECRET
  )
fi

# BotID's host on Vercel.
if has_section botid; then
  : "${VERCEL_TOKEN:?} ${VERCEL_ORG_ID:?} ${VERCEL_PROJECT_ID:?}"
  edge_secret=$(secret "$(section_secret edge)")
  (cd "$here/botid" && npx --yes "vercel@$VERCEL_VERSION" deploy --prod --yes --token "$VERCEL_TOKEN" \
    --env "PROVING_GROUND_ORIGIN=$origin" --env "PROVING_GROUND_EDGE_SECRET=$edge_secret")
fi
