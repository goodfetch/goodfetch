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
CLOUDFLARED_SHA256_ARM64=113022beb797eb4bb1fa4a32f451aac7ea013dbfad1a55ee22b59c424bf2d373
ANUBIS_VERSION=1.29.0
ANUBIS_SHA256=c61c51446172c246a561f454be393c5652097151162fe7a383db9ce66ab2f205
ANUBIS_SHA256_ARM64=59a44bf96d815b681358f9f69f578f14073c93d3aaf2539c8ca53399b85f15ed
CAPD_VERSION=4.0.23
GOAWAY_VERSION=0.7.0
XCADDY_VERSION=0.4.5
CORAZA_CADDY_VERSION=v2.6.2
OWASP_CRS_VERSION=4.31.0
OWASP_CRS_SHA256=70e8c32ea5b57962a9081c74b738a498dcd299b1fc32099de6444b8ca5cdd8f5
CERBERUS_VERSION=v0.5.0
CADDY_DEFENDER_VERSION=v0.10.2
CADDY_CROWDSEC_VERSION=v0.15.1
IOCAINE_VERSION=3.6.0
HELLPOT_VERSION=0.5.4
CROWDSEC_VERSION=1.8.3
CROWDSEC_SHA256=276c7f6eebdc228f2ec5843daabfd0af6183dd7c4603a3033998c17fbb480aa3
CROWDSEC_SHA256_ARM64=d8f25f44fe4b863de89e9fc587ecc01e74949fbc3c14d312a122e68aafb5ed75
BUNKERWEB_IMAGE=docker.io/bunkerity/bunkerweb-all-in-one:1.6.19
BUNKERWEB_MIN_RAM_MIB=4096
BUNKERWEB_RECOMMENDED_RAM_MIB=8192
VERCEL_VERSION=65.12.1
WRANGLER_VERSION=4.20.0

fail() {
  echo "deploy.sh: $*" >&2
  exit 1
}

# Normalizes target host architecture (`amd64` / `x86_64` -> `amd64`,
# `arm64` / `aarch64` -> `arm64`) and refuses unknown architectures fail-closed.
resolve_arch() {
  case "${1:-amd64}" in
    amd64 | x86_64) printf 'amd64\n' ;;
    arm64 | aarch64) printf 'arm64\n' ;;
    *) fail "unsupported target architecture \`$1\` (expected amd64 or arm64)" ;;
  esac
}

# Enforces BunkerWeb's RAM gate fail-closed (#4640):
# - Recommended: >= 8 GiB (8192 MiB) RAM (swap optional).
# - Hard floor: >= 4 GiB (4096 MiB) RAM WITH swap configured (> 0 MiB).
# - Refuses any host below 4 GiB RAM (1-2 GiB hosts) or below 8 GiB without swap.
check_bunkerweb_ram() {
  local ram_mib=${1:?ram_mib required}
  local swap_mib=${2:?swap_mib required}
  [[ $ram_mib =~ ^[0-9]+$ && $swap_mib =~ ^[0-9]+$ ]] || fail "invalid RAM/swap MiB values: $ram_mib / $swap_mib"
  if ((ram_mib < BUNKERWEB_MIN_RAM_MIB)); then
    fail "BunkerWeb ($BUNKERWEB_IMAGE) refused: host RAM ${ram_mib} MiB is below the 4 GiB (${BUNKERWEB_MIN_RAM_MIB} MiB) hard floor (8 GiB recommended)"
  fi
  if ((ram_mib < BUNKERWEB_RECOMMENDED_RAM_MIB && swap_mib == 0)); then
    fail "BunkerWeb ($BUNKERWEB_IMAGE) refused: host RAM ${ram_mib} MiB is below 8 GiB (${BUNKERWEB_RECOMMENDED_RAM_MIB} MiB) and no swap is configured"
  fi
}

# Derives the 64-lowercase-hex-character Ed25519 public verifying key from a
# 64-hex-character RFC 8032 Ed25519 private signing seed so `anubis.env` receives
# `ED25519_PRIVATE_KEY_HEX` while `online.env` receives only the matching public key.
derive_ed25519_public_key() {
  local seed_hex=${1:?ed25519 seed hex required}
  [[ $seed_hex =~ ^[0-9a-fA-F]{64}$ ]] || fail "Anubis Ed25519 private seed must be 64 hexadecimal characters"
  node -e '
const crypto = require("node:crypto");
const seedHex = process.argv[1];
const pkcs8Prefix = Buffer.from("302e020100300506032b657004220420", "hex");
const priv = crypto.createPrivateKey({
  key: Buffer.concat([pkcs8Prefix, Buffer.from(seedHex, "hex")]),
  format: "der",
  type: "pkcs8",
});
const spki = crypto.createPublicKey(priv).export({ format: "der", type: "spki" });
process.stdout.write(spki.subarray(12).toString("hex") + "\n");
' "$seed_hex"
}

# Whether `cfg_path` has the section `name`.
has_section_in() {
  grep -qx "\[$2\]" "$1"
}

# The `key` value of `cfg_path`'s section `name`, if it names one.
section_value_in() {
  awk -v section="[$2]" -v key="$3" '
    /^\[/ { inside = ($0 == section) }
    inside && $1 == key { gsub(/"/, "", $3); print $3 }
  ' "$1"
}

# Validates that all enabled Anubis sections (`anubis`, `anubis_metarefresh`,
# `anubis_preact`) agree on normalized `algorithm` (`hs512` or `ed25519`) and
# `secret_env`, echoing `<alg> <secret_env>` when at least one section is enabled.
validate_anubis_config() {
  local cfg_path=${1:?config path required}
  local expected_alg=""
  local expected_env=""
  local section raw_alg norm_alg sec_env
  for section in anubis anubis_metarefresh anubis_preact; do
    if ! has_section_in "$cfg_path" "$section"; then
      continue
    fi
    raw_alg=$(section_value_in "$cfg_path" "$section" algorithm)
    case "${raw_alg:-hs512}" in
      hs512) norm_alg="hs512" ;;
      ed25519 | eddsa) norm_alg="ed25519" ;;
      *) fail "unsupported Anubis algorithm \`$raw_alg\` in [$section]" ;;
    esac
    sec_env=$(section_value_in "$cfg_path" "$section" secret_env)
    [[ -n $sec_env ]] || fail "[$section] is missing secret_env"
    if [[ -z $expected_alg ]]; then
      expected_alg=$norm_alg
      expected_env=$sec_env
    else
      [[ $norm_alg == "$expected_alg" ]] || fail "Anubis sections disagree on algorithm ([$section] sets $norm_alg, expected $expected_alg)"
      [[ $sec_env == "$expected_env" ]] || fail "Anubis sections disagree on secret_env ([$section] sets $sec_env, expected $expected_env)"
    fi
  done
  if [[ -n $expected_alg ]]; then
    printf '%s %s\n' "$expected_alg" "$expected_env"
  fi
}

# Renders the xcaddy `Caddyfile` from the base template, injecting the global
# `crowdsec { ... }` app and `/crowdsec*` route ONLY when `[crowdsec]` is
# enabled so non-CrowdSec xcaddy deployments never fail startup on an empty key.
render_caddyfile() {
  local base_file=${1:?base Caddyfile required}
  local crowdsec_enabled=${2:?true|false required}
  local out_file=${3:?output path required}
  case "$crowdsec_enabled" in
    true | false) ;;
    *) fail "render_caddyfile expects true or false, got \`$crowdsec_enabled\`" ;;
  esac
  awk -v cs="$crowdsec_enabled" '
    /# __GOODFETCH_CROWDSEC_GLOBAL__/ {
      if (cs == "true") {
        print "\torder crowdsec before appsec"
        print "\torder appsec before reverse_proxy"
        print "\tcrowdsec {"
        print "\t\tapi_url http://127.0.0.1:8080"
        print "\t\tapi_key {env.CROWDSEC_BOUNCER_API_KEY}"
        print "\t\tticker_interval 15s"
        print "\t\tappsec_url http://127.0.0.1:7422"
        print "\t\tappsec_fail_open false"
        print "\t}"
      }
      next
    }
    /# __GOODFETCH_CROWDSEC_HANDLE__/ {
      if (cs == "true") {
        print "\thandle /crowdsec* {"
        print "\t\tcrowdsec"
        print "\t\tappsec"
        print "\t\treverse_proxy http://127.0.0.1:8920 {"
        print "\t\t\theader_up Host challenges.test"
        print "\t\t\theader_up X-Proving-Ground-Edge {env.PROVING_GROUND_EDGE_SECRET}"
        print "\t\t\theader_up X-Proving-Ground-Crowdsec passed"
        print "\t\t}"
        print "\t}"
      }
      next
    }
    { print }
  ' "$base_file" >"$out_file"
}

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

case "${1:-}" in
  --check-arch)
    resolve_arch "${2:-}" >/dev/null
    exit 0
    ;;
  --check-bunkerweb-ram)
    check_bunkerweb_ram "${2:-}" "${3:-}"
    exit 0
    ;;
  --derive-ed25519-pub)
    derive_ed25519_public_key "${2:-}"
    exit 0
    ;;
  --validate-anubis)
    validate_anubis_config "${2:-}"
    exit 0
    ;;
  --render-caddyfile)
    render_caddyfile "$here/Caddyfile" "${2:-}" "${3:-}"
    exit 0
    ;;
esac

TARGET_ARCH=$(resolve_arch "${PROVING_GROUND_DEPLOY_ARCH:-amd64}")
binary=${1:?usage: deploy.sh <the built goodfetch-proving-ground binary>}
config=$here/online.toml

# Whether online.toml has the section `name`.
has_section() {
  has_section_in "$config" "$1"
}

# The `key` value of online.toml's section `name`, if it names one.
section_value() {
  section_value_in "$config" "$1" "$2"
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

# Validate Anubis configuration up front so Ed25519 private seeds are derived
# into public verifying keys for `online.env` and never leaked to the copy.
anubis_alg=""
anubis_secret_env=""
if anubis_meta=$(validate_anubis_config "$config") && [[ -n $anubis_meta ]]; then
  read -r anubis_alg anubis_secret_env <<<"$anubis_meta"
fi

# The copy, its configuration and its secrets.
install -m 755 "$binary" "$opt/goodfetch-proving-ground"
install -m 644 "$config" "$here/cloudflared.yml" "$opt/"
services=(goodfetch-proving-ground.service goodfetch-cloudflared.service)
(
  umask 077
  awk '$1 == "secret_env" { gsub(/"/, "", $3); print $3 }' "$config" | sort -u | while read -r name; do
    value=$(secret "$name")
    if [[ $anubis_alg == ed25519 && $name == "$anubis_secret_env" ]]; then
      value=$(derive_ed25519_public_key "$value")
    fi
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
cloudflared_sha=$CLOUDFLARED_SHA256
if [[ $TARGET_ARCH == arm64 ]]; then
  cloudflared_sha=$CLOUDFLARED_SHA256_ARM64
fi
curl -fsSL -o "$work/cloudflared" \
  "https://github.com/cloudflare/cloudflared/releases/download/$CLOUDFLARED_VERSION/cloudflared-linux-$TARGET_ARCH"
echo "$cloudflared_sha  $work/cloudflared" | sha256sum --check --quiet
install -m 755 "$work/cloudflared" "$opt/cloudflared"

# Anubis v1.29.0, signing with the key whose counterpart the copy verifies, and
# loading path-routed PoW / metarefresh / preact challenge policies.
if [[ -n $anubis_alg ]]; then
  anubis_key=$(secret "$anubis_secret_env")
  (
    umask 077
    if [[ $anubis_alg == ed25519 ]]; then
      printf 'ED25519_PRIVATE_KEY_HEX=%s\n' "$anubis_key" >"$etc/anubis.env"
    else
      printf 'HS512_SECRET=%s\n' "$anubis_key" >"$etc/anubis.env"
    fi
  )
  install -m 644 "$here/anubis-policies.yaml" "$opt/"
  anubis_sha=$ANUBIS_SHA256
  if [[ $TARGET_ARCH == arm64 ]]; then
    anubis_sha=$ANUBIS_SHA256_ARM64
  fi
  curl -fsSL -o "$work/anubis.tar.gz" \
    "https://github.com/TecharoHQ/anubis/releases/download/v$ANUBIS_VERSION/anubis-$ANUBIS_VERSION-linux-$TARGET_ARCH.tar.gz"
  echo "$anubis_sha  $work/anubis.tar.gz" | sha256sum --check --quiet
  tar -xzf "$work/anubis.tar.gz" -C "$work"
  install -m 755 "$work/anubis-$ANUBIS_VERSION-linux-$TARGET_ARCH/bin/anubis" "$opt/anubis"
  services+=(goodfetch-anubis.service)
fi

# Optional loopback Cap parity service when `[cap]` sets `mode = "loopback"`.
cap_mode=$(section_value cap mode || true)
if has_section cap && [[ $cap_mode == loopback ]]; then
  capd_bin=${PROVING_GROUND_CAPD_BIN:-}
  [[ -n $capd_bin && -x $capd_bin ]] || fail "PROVING_GROUND_CAPD_BIN is unset or not executable (expected pinned capd $CAPD_VERSION)"
  install -m 755 "$capd_bin" "$opt/capd"
  cap_secret=$(secret "$(section_secret cap)")
  (
    umask 077
    printf 'PROVING_GROUND_CAP_SECRET=%s\n' "$cap_secret" >"$etc/cap.env"
  )
  services+=(goodfetch-cap.service)
fi

# Shared `[edge]` secret file for loopback reverse proxies (`xcaddy`, `bunkerweb`).
needs_edge_env=false
if has_section goaway || has_section coraza || has_section cerberus || has_section caddy_defender || has_section crowdsec || has_section bunkerweb; then
  needs_edge_env=true
fi
if [[ $needs_edge_env == true ]]; then
  edge_secret_for_proxy=$(secret "$(section_secret edge)")
  (
    umask 077
    printf 'PROVING_GROUND_EDGE_SECRET=%s\n' "$edge_secret_for_proxy" >"$etc/edge.env"
  )
fi

# GoAway v0.7.0 (built statically in the workflow at pinned v0.7.0 commit SHA).
if has_section goaway; then
  goaway_bin=${PROVING_GROUND_GOAWAY_BIN:-}
  [[ -n $goaway_bin && -x $goaway_bin ]] || fail "PROVING_GROUND_GOAWAY_BIN is unset or not executable (expected pinned go-away v$GOAWAY_VERSION)"
  install -m 755 "$goaway_bin" "$opt/go-away"
  install -m 644 "$here/goaway-config.yaml" "$here/goaway-policy.yaml" "$opt/"
  services+=(goodfetch-goaway.service)
fi

# Single compiled xcaddy binary (`coraza-caddy` + OWASP CRS + `cerberus` + `caddy-defender`
# + CrowdSec bouncer + internal loopback GoAway header-injector on 127.0.0.1:8929).
if has_section goaway || has_section coraza || has_section cerberus || has_section caddy_defender || has_section crowdsec; then
  xcaddy_bin=${PROVING_GROUND_XCADDY_BIN:-}
  [[ -n $xcaddy_bin && -x $xcaddy_bin ]] || fail "PROVING_GROUND_XCADDY_BIN is unset or not executable (expected xcaddy $XCADDY_VERSION with coraza-caddy $CORAZA_CADDY_VERSION, cerberus $CERBERUS_VERSION, caddy-defender $CADDY_DEFENDER_VERSION, caddy-crowdsec-bouncer $CADDY_CROWDSEC_VERSION)"
  install -m 755 "$xcaddy_bin" "$opt/xcaddy"
  crowdsec_enabled=false
  if has_section crowdsec; then
    crowdsec_enabled=true
  fi
  render_caddyfile "$here/Caddyfile" "$crowdsec_enabled" "$opt/Caddyfile"
  chmod 644 "$opt/Caddyfile"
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

# Iocaine v3.6.0 Markov labyrinth (built in workflow at pinned v3.6.0).
if has_section iocaine; then
  iocaine_bin=${PROVING_GROUND_IOCAINE_BIN:-}
  [[ -n $iocaine_bin && -x $iocaine_bin ]] || fail "PROVING_GROUND_IOCAINE_BIN is unset or not executable (expected pinned iocaine $IOCAINE_VERSION)"
  install -m 755 "$iocaine_bin" "$opt/iocaine"
  install -m 644 "$here/iocaine-config.kdl" "$opt/"
  services+=(goodfetch-iocaine.service)
fi

# HellPot v0.5.4 slow-drip HTTP stream tarpit (built statically in workflow).
if has_section hellpot; then
  hellpot_bin=${PROVING_GROUND_HELLPOT_BIN:-}
  [[ -n $hellpot_bin && -x $hellpot_bin ]] || fail "PROVING_GROUND_HELLPOT_BIN is unset or not executable (expected pinned hellpot v$HELLPOT_VERSION)"
  install -m 755 "$hellpot_bin" "$opt/hellpot"
  install -m 644 "$here/hellpot-config.toml" "$opt/"
  services+=(goodfetch-hellpot.service)
fi

# CrowdSec v1.8.3 local LAPI + local AppSec (strictly zero CAPI telemetry).
if has_section crowdsec; then
  if [[ $TARGET_ARCH == amd64 ]]; then
    curl -fsSL -o "$work/crowdsec-release.tgz" \
      "https://github.com/crowdsecurity/crowdsec/releases/download/v$CROWDSEC_VERSION/crowdsec-release.tgz"
    echo "$CROWDSEC_SHA256  $work/crowdsec-release.tgz" | sha256sum --check --quiet
    mkdir -p "$work/crowdsec"
    tar -xzf "$work/crowdsec-release.tgz" -C "$work/crowdsec" --strip-components=1
    install -m 755 "$work/crowdsec/cmd/crowdsec/crowdsec" "$opt/crowdsec"
    install -m 755 "$work/crowdsec/cmd/crowdsec-cli/cscli" "$opt/cscli"
  else
    crowdsec_bin=${PROVING_GROUND_CROWDSEC_BIN:-}
    cscli_bin=${PROVING_GROUND_CSCLI_BIN:-}
    [[ -n $crowdsec_bin && -x $crowdsec_bin && -n $cscli_bin && -x $cscli_bin ]] || fail "PROVING_GROUND_CROWDSEC_BIN and PROVING_GROUND_CSCLI_BIN are required for arm64 (built from verified crowdsec-v$CROWDSEC_VERSION-vendor.tar.xz sha256=$CROWDSEC_SHA256_ARM64)"
    install -m 755 "$crowdsec_bin" "$opt/crowdsec"
    install -m 755 "$cscli_bin" "$opt/cscli"
  fi
  install -m 644 "$here/crowdsec-config.yaml" "$opt/crowdsec-config.yaml"
  install -m 644 "$here/crowdsec-appsec.yaml" "$opt/crowdsec-appsec.yaml"
  services+=(goodfetch-crowdsec.service)
fi

# Optional RAM-gated isolated BunkerWeb v1.6.19 (AGPL-3.0) rootless Podman unit.
if has_section bunkerweb; then
  services+=(goodfetch-bunkerweb.service)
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
if [[ " $* " =~ " goodfetch-crowdsec.service " ]]; then
  install -d -m 750 /etc/crowdsec /etc/crowdsec/acquis.d /etc/crowdsec/hub /etc/crowdsec/notifications /var/lib/crowdsec /var/lib/crowdsec/data
  install -m 640 /opt/goodfetch-proving-ground/crowdsec-config.yaml /etc/crowdsec/config.yaml
  install -m 640 /opt/goodfetch-proving-ground/crowdsec-appsec.yaml /etc/crowdsec/acquis.d/appsec.yaml
  if [[ ! -f /etc/crowdsec/simulation.yaml ]]; then
    printf 'simulation: false\n' >/etc/crowdsec/simulation.yaml
  fi
  if [[ ! -f /etc/crowdsec/acquis.yaml ]]; then
    printf '# Acquisition configs live under /etc/crowdsec/acquis.d/\n' >/etc/crowdsec/acquis.yaml
  fi
  if [[ ! -f /etc/crowdsec/profiles.yaml ]]; then
    cat >/etc/crowdsec/profiles.yaml <<'PROFILES'
name: default_ip_remediation
filters:
  - Alert.Remediation == true && Alert.GetScope() == "Ip"
decisions:
  - type: ban
    duration: 4h
on_success: break
PROFILES
  fi
  if [[ ! -f /etc/crowdsec/local_api_credentials.yaml ]]; then
    /opt/goodfetch-proving-ground/cscli -c /etc/crowdsec/config.yaml machines add -a --force
  fi
  /opt/goodfetch-proving-ground/cscli -c /etc/crowdsec/config.yaml hub update
  /opt/goodfetch-proving-ground/cscli -c /etc/crowdsec/config.yaml collections install crowdsecurity/appsec-virtual-patching crowdsecurity/appsec-generic-rules --force
  /opt/goodfetch-proving-ground/cscli -c /etc/crowdsec/config.yaml bouncers delete goodfetch-xcaddy >/dev/null 2>&1 || true
  bouncer_key=$(/opt/goodfetch-proving-ground/cscli -c /etc/crowdsec/config.yaml bouncers add goodfetch-xcaddy -o raw)
  (
    umask 077
    printf 'CROWDSEC_BOUNCER_API_KEY=%s\n' "$bouncer_key" >/etc/goodfetch-proving-ground/crowdsec-bouncer.env
  )
fi
if [[ " $* " =~ " goodfetch-bunkerweb.service " ]]; then
  ram_kib=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
  swap_kib=$(awk '/^SwapTotal:/ { print $2 }' /proc/meminfo)
  ram_mib=$((ram_kib / 1024))
  swap_mib=$((swap_kib / 1024))
  if ((ram_mib < 4096)); then
    echo "deploy.sh: BunkerWeb refused: host RAM ${ram_mib} MiB is below 4 GiB hard floor (8 GiB recommended)" >&2
    exit 1
  fi
  if ((ram_mib < 8192 && swap_mib == 0)); then
    echo "deploy.sh: BunkerWeb refused: host RAM ${ram_mib} MiB is below 8 GiB and no swap is configured" >&2
    exit 1
  fi
  id -u goodfetch-bunkerweb >/dev/null 2>&1 || useradd --system --create-home --shell /usr/sbin/nologin goodfetch-bunkerweb
  command -v podman >/dev/null 2>&1 || { echo "deploy.sh: rootless podman is required for BunkerWeb (never installs host nginx)" >&2; exit 1; }
  loginctl enable-linger goodfetch-bunkerweb >/dev/null 2>&1 || true
fi
for optional_unit in goodfetch-anubis.service goodfetch-cap.service goodfetch-goaway.service goodfetch-xcaddy.service goodfetch-iocaine.service goodfetch-hellpot.service goodfetch-crowdsec.service goodfetch-bunkerweb.service; do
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

# Cap (`@cap.js/server@4.0.5`) on Cloudflare Workers Free (`workerd`, $0) by default.
if has_section cap && [[ $cap_mode != loopback ]]; then
  : "${CLOUDFLARE_API_TOKEN:?} ${CLOUDFLARE_ACCOUNT_ID:?}"
  cap_secret=$(secret "$(section_secret cap)")
  (
    cd "$here/cap"
    npm ci --omit=dev --offline --no-audit --no-fund --no-update-notifier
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
