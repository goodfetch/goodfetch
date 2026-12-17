#!/usr/bin/env bash
# Installs the distribution's Chromium package from free package mirrors on
# Linux cells where Chrome for Testing has no build (linux-arm64-gnu,
# linux-arm64-musl and linux-x64-musl; ADR 0024; issue 2556), before ADR
# 0043's outbound-traffic deny:
# - Alpine (musl): `apk add --no-cache chromium` from Alpine's mirror.
# - Debian: `apt-get install chromium` from Debian's mirror.
# - Ubuntu (hosted `ubuntu-24.04` / `ubuntu-24.04-arm` runners): Ubuntu's own
#   `chromium-browser` package is a Snap wrapper that fails inside test temp
#   folders, so this installs the free native `.deb` `chromium` package from
#   `ppa:xtradeb/apps`, placing `/usr/bin/chromium` and
#   `/usr/lib/chromium/chromium` (already covered by `/etc/apparmor.d/chromium`
#   for unprivileged user namespaces).
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)

as_root() {
  if [[ "$(id -u)" -eq 0 ]]; then "$@"; else sudo -n "$@"; fi
}

load_apparmor_profile() {
  local parser restricted=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
  local profile_src="$root/ci/apparmor/goodfetch-distribution-chromium"
  parser=$(PATH="$PATH:/usr/sbin:/sbin" command -v apparmor_parser || true)
  if [[ "$(cat "$restricted" 2>/dev/null)" == 1 && -n "$parser" && -f "$profile_src" ]]; then
    as_root install -m 0644 "$profile_src" /etc/apparmor.d/goodfetch-distribution-chromium
    as_root "$parser" --replace /etc/apparmor.d/goodfetch-distribution-chromium
  fi
}

if command -v apk >/dev/null 2>&1; then
  as_root apk add --no-cache chromium
elif [[ -r /etc/os-release ]]; then
  distro_id=""
  while IFS='=' read -r key value; do
    if [[ "$key" == "ID" ]]; then
      distro_id="${value//\"/}"
      break
    fi
  done </etc/os-release
  case "$distro_id" in
    debian)
      as_root apt-get update -qq
      as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends chromium
      ;;
    ubuntu)
      as_root apt-get update -qq
      as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends software-properties-common
      as_root add-apt-repository -y ppa:xtradeb/apps
      as_root apt-get update -qq
      as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends chromium
      ;;
    *)
      echo "error: unsupported Linux distribution for distribution Chromium: ${distro_id:-unknown}" >&2
      exit 2
      ;;
  esac
else
  echo "error: cannot identify Linux distribution to install Chromium" >&2
  exit 2
fi

load_apparmor_profile

for candidate in /usr/bin/chromium /usr/bin/chromium-browser /usr/lib/chromium/chromium; do
  if [[ -x "$candidate" ]]; then
    "$candidate" --version
    exit 0
  fi
done

echo "error: distribution Chromium installed, but no expected candidate executable was found" >&2
exit 1
