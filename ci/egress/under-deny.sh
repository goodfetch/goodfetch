#!/usr/bin/env bash
# Runs a step's command where ADR 0043's deny applies, on a runner's own
# system (ci/egress/egress.sh says how each is denied):
#   ci/egress/under-deny.sh <command>…
# On a hosted Linux runner, in the deny's network namespace, as the runner's
# own user; on Windows, as is, since the firewall's rules block the
# product's programs wherever they run.
# Cargo, uv and pnpm run offline, from what the job fetched before the deny.
# It refuses to run before the deny is in place. In the owner's machine's VM,
# steps run through ci/vm/exec.sh instead.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=ci/egress/host.sh
source "$here/host.sh"

[[ $# -gt 0 ]] || {
  echo "usage: ci/egress/under-deny.sh <command>…" >&2
  exit 2
}
[[ -f "$DENY_STATE" ]] || {
  echo "error: the deny is not in place; run ci/egress/egress.sh deny first" >&2
  exit 2
}
export CARGO_NET_OFFLINE=true UV_OFFLINE=1 npm_config_offline=true \
  PIP_DISABLE_PIP_VERSION_CHECK=1 NO_UPDATE_NOTIFIER=1 \
  npm_config_update_notifier=false \
  PNPM_CONFIG_MANAGE_PACKAGE_MANAGER_VERSIONS=false \
  DENO_NO_UPDATE_CHECK=1

pid_file=""
sudo_pid=""

forward_signal() {
  local sig=$1
  local child_pid=""
  local waited=0
  trap '' INT TERM HUP
  while [[ -n "$pid_file" && ! -s "$pid_file" && -n "$sudo_pid" && -d "/proc/$sudo_pid" ]] && ((waited < 20)); do
    sleep 0.05
    waited=$((waited + 1))
  done
  if [[ -n "$pid_file" && -s "$pid_file" ]]; then
    child_pid=$(<"$pid_file")
  fi
  if [[ -n "$child_pid" ]]; then
    kill "-$sig" -- "-$child_pid" 2>/dev/null || kill "-$sig" "$child_pid" 2>/dev/null || true
    waited=0
    while (kill -0 -- "-$child_pid" 2>/dev/null || kill -0 "$child_pid" 2>/dev/null) && ((waited < 50)); do
      sleep 0.1
      waited=$((waited + 1))
    done
    if kill -0 -- "-$child_pid" 2>/dev/null || kill -0 "$child_pid" 2>/dev/null; then
      kill -KILL -- "-$child_pid" 2>/dev/null || kill -KILL "$child_pid" 2>/dev/null || true
    fi
  fi
  if [[ -n "$sudo_pid" ]]; then
    wait "$sudo_pid" 2>/dev/null || true
  fi
  if [[ -n "$pid_file" ]]; then
    rm -f "$pid_file"
  fi
  case "$sig" in
    INT) exit 130 ;;
    TERM) exit 143 ;;
    HUP) exit 129 ;;
    *) exit 143 ;;
  esac
}

backend=$(deny_backend)
case "$backend" in
  namespace)
    uid=$(id -u)
    gid=$(id -g)
    env_args=(
      "PATH=$PATH"
      "USER=$(id -un)"
      "LOGNAME=$(id -un)"
      "GOODFETCH_EGRESS_NETNS=1"
    )
    if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
      env_args+=("XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR")
    fi
    if [[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
      env_args+=("DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS")
    fi
    # Keep this runner-owned shell as the step's direct child rather than
    # `exec sudo` (whose UID 0 causes EPERM when GitHub Actions Runner.Worker
    # sends SIGINT/SIGTERM on timeout or cancellation). Use `nsenter --net` plus
    # a private mount namespace for `/etc/netns/$NAMESPACE/*` instead of
    # `ip netns exec`, which detaches `/sys/fs/cgroup` and marks `/` MS_SLAVE.
    pid_file=$(mktemp "${TMPDIR:-/tmp}/goodfetch-under-deny.XXXXXX")
    trap 'rm -f "$pid_file"' EXIT
    trap 'forward_signal INT' INT
    trap 'forward_signal TERM' TERM
    trap 'forward_signal HUP' HUP

    IFS= read -r -d '' mount_etc_script <<'EOF' || true
ns=$1
shift
if [ -d "/etc/netns/$ns" ]; then
  for src in "/etc/netns/$ns"/*; do
    [ -f "$src" ] || continue
    name=${src##*/}
    if [ -e "/etc/$name" ]; then
      mount --bind "$src" "/etc/$name"
    fi
  done
  if [ -f "/etc/netns/$ns/resolv.conf" ] && [ -e /run/systemd/resolve/resolv.conf ]; then
    mount --bind "/etc/netns/$ns/resolv.conf" /run/systemd/resolve/resolv.conf
  fi
fi
exec "$@"
EOF
    IFS= read -r -d '' record_pid_script <<'EOF' || true
pid_file=$1
shift
printf "%s\n" "$$" >"$pid_file"
exec "$@"
EOF

    sudo --preserve-env \
      nsenter --net="/var/run/netns/$NAMESPACE" -- \
      unshare --mount --propagation private -- \
      sh -c "$mount_etc_script" _ "$NAMESPACE" \
      setpriv --reuid="$uid" --regid="$gid" --init-groups -- \
      setsid --wait -- \
      sh -c "$record_pid_script" _ "$pid_file" \
      env "${env_args[@]}" "$@" <&0 &
    sudo_pid=$!
    rc=0
    wait "$sudo_pid" || rc=$?
    exit "$rc"
    ;;
  windows)
    # Git for Windows' `Git\bin\bash.exe` wrapper (`git-wrapper.c`) prepends
    # `<Git>\usr\bin` ahead of `GITHUB_PATH` on every `shell: bash` step.
    # Re-prepend MSVC `Hostx64/x64` ahead of `/usr/bin` before execing tests so
    # `rustc` (including inside `TestEnv`) resolves Microsoft's `link.exe`.
    msvc_bin="${GOODFETCH_MSVC_BIN_DIR:-}"
    if [[ -z "$msvc_bin" && -n "${VCToolsInstallDir:-}" ]]; then
      vc_tools="${VCToolsInstallDir%\\}"
      vc_tools="${vc_tools%/}"
      msvc_bin="${vc_tools}\\bin\\Hostx64\\x64"
    fi
    if [[ -n "$msvc_bin" ]]; then
      if command -v cygpath >/dev/null 2>&1; then
        msvc_bin=$(cygpath -u "$msvc_bin")
      fi
      msvc_bin="${msvc_bin%/}"
      if [[ -x "$msvc_bin/link.exe" ]]; then
        case "$PATH:" in
          "$msvc_bin:"*) ;;
          *) export PATH="$msvc_bin:$PATH" ;;
        esac
      fi
    fi
    exec "$@"
    ;;
  vm)
    echo "error: in the job's VM, run the step through ci/vm/exec.sh" >&2
    exit 2
    ;;
  container)
    echo "error: in the hosted tier's container, run the step through ci/hosted/exec.sh" >&2
    exit 2
    ;;
esac
