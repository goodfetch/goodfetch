#!/usr/bin/env bash
# Starts the job's throwaway VM on the owner's machine (ADR 0135) and loads
# the images the job runs into it:
#   ci/vm/start.sh read-only|writable [ci] [playwright]
# `ci` is the CI image (the default when no image is named); `playwright` is
# the pinned Playwright image of the visual projects (ADR 0073), fetched here,
# before any of the job's own steps. With the CI image, it then starts the
# job's container, which restores the build cache and makes every download
# the job needs (in-container.sh prepare), all before ADR 0043's deny.
#
# The job's workspace is mounted writable at /work. The cache folder
# ($GOODFETCH_CACHE_FOLDER, set in the runner's .env by the owner, #1562) is
# mounted at /cache: read-only for every pull-request job, writable only for
# the cache-warming job on `main`.
set -euo pipefail

cache_mode=${1:?usage: ci/vm/start.sh read-only|writable [ci] [playwright]}
shift
images=("$@")
[[ ${#images[@]} -eq 0 ]] && images=(ci)
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=ci/vm/common.sh
source "$here/common.sh"

case "$cache_mode" in
  read-only) cache_writable=false cache_flag=ro ;;
  writable) cache_writable=true cache_flag=rw ;;
  *) echo "error: the cache mode is read-only or writable, not $cache_mode" >&2; exit 2 ;;
esac
for image in "${images[@]}"; do
  case "$image" in
    ci | playwright) ;;
    *) echo "error: the image is ci or playwright, not $image" >&2; exit 2 ;;
  esac
done

cache_folder=${GOODFETCH_CACHE_FOLDER:?the runner sets GOODFETCH_CACHE_FOLDER in its .env (#1562)}
workspace=${GITHUB_WORKSPACE:-$(pwd)}

# A VM an earlier job left behind is destroyed first.
limactl delete --force "$VM_NAME" >/dev/null 2>&1 || true
rm -f "$EGRESS_STATE"

mounts=$(printf '[{"location":"%s","mountPoint":"/work","writable":true},{"location":"%s","mountPoint":"/cache","writable":%s}]' \
  "$workspace" "$cache_folder" "$cache_writable")
limactl create --tty=false --name="$VM_NAME" --set=".mounts=$mounts" "$here/lima.yaml"
limactl start --tty=false "$VM_NAME"

for image in "${images[@]}"; do
  case "$image" in
    ci)
      # Load the CI image from the cache folder, or build it when the folder
      # lacks this version (and, for the cache-warming job, save it there).
      image_tar="/cache/image/$CI_IMAGE.tar"
      vm_shell bash -euo pipefail -c "
        if [ -f '$image_tar' ]; then
          nerdctl load --input '$image_tar'
        else
          nerdctl build --platform linux/amd64 --tag '$CI_IMAGE' /work/ci/image
          if [ '$cache_writable' = true ]; then
            mkdir -p /cache/image
            nerdctl save --output '$image_tar.partial' '$CI_IMAGE'
            mv '$image_tar.partial' '$image_tar'
          fi
        fi
      "
      ;;
    playwright)
      # Load the pinned Playwright image from the cache folder, or pull it by
      # digest, which fixes its content and its Linux x86-64 platform (and,
      # for the cache-warming job, save it there).
      image_tar="/cache/image/playwright-${PLAYWRIGHT_DIGEST#sha256:}.tar"
      vm_shell bash -euo pipefail -c "
        if [ -f '$image_tar' ]; then
          nerdctl load --input '$image_tar'
        else
          nerdctl pull --quiet --platform linux/amd64 '$PLAYWRIGHT_IMAGE'
          if [ '$cache_writable' = true ]; then
            mkdir -p /cache/image
            nerdctl save --platform linux/amd64 --output '$image_tar.partial' '$PLAYWRIGHT_IMAGE'
            mv '$image_tar.partial' '$image_tar'
          fi
        fi
      "
      ;;
  esac
done

# The job's container lives as long as the VM, so what `just fetch` installs
# before the deny serves every later step. It boots systemd as PID 1 so
# ci/os-services.sh starts the user's manager there, as in ci/hosted/start.sh
# (#1586, #3380): `daemon install`'s tests and Collie's governor test need it.
# A privileged container in a private cgroup namespace gives systemd a writable
# cgroup tree of its own, gives `DnsNamespace` its user, network and mount
# namespaces as the container's root (ADR 0067), gives `tc` CAP_NET_ADMIN, and
# leaves seccomp unconfined for goodfetch-confinement's positive-control probes.
#
# The boot is awaited from the VM without joining the container's cgroup, never
# through `nerdctl exec` before boot ends (same reason as ci/hosted/start.sh: a
# process in the container's root cgroup keeps systemd from enabling the memory
# controller). Under Lima's rootless containerd (`containerd.user: true`), the
# container runs in a child user namespace, so `nsenter` passes `--user` when
# the target's user namespace differs from the VM's.
for image in "${images[@]}"; do
  [[ "$image" == ci ]] || continue
  vm_shell nerdctl run --detach --name "$CONTAINER" --platform linux/amd64 \
    --privileged --cgroupns private --tmpfs /run --tmpfs /run/lock \
    --volume /work:/work --volume "/cache:/cache:$cache_flag" \
    --env CI=true --env "GOODFETCH_CACHE_MODE=$cache_mode" \
    --env GOODFETCH_TEST_DNS_NAMESPACE=user_namespace \
    "$CI_IMAGE" /sbin/init >/dev/null
  # systemd's own socket comes first; then the boot ends, `degraded` when a
  # unit a container cannot run (loading kernel modules) failed.
  vm_shell bash -euo pipefail -s -- "$CONTAINER" <<'EOF'
container=$1
pid=$(nerdctl inspect --format '{{.State.Pid}}' "$container")
state=
if [[ -n "$pid" && "$pid" -gt 0 ]] &&
  timeout 120 bash -c 'until sudo test -S "/proc/$1/root/run/systemd/private"; do sudo test -d "/proc/$1" || exit 1; sleep 0.2; done' _ "$pid"; then
  nsenter_args=(--target "$pid" --mount --pid)
  if [[ "$(sudo readlink "/proc/$pid/ns/user")" != "$(readlink /proc/self/ns/user)" ]]; then
    nsenter_args+=(--user)
  fi
  state=$(timeout 120 sudo nsenter "${nsenter_args[@]}" -- systemctl is-system-running --wait) || true
fi
if [[ "$state" != running && "$state" != degraded ]]; then
  echo "error: systemd did not boot in the job's container (${state:-no answer})" >&2
  nerdctl logs "$container" >&2 || true
  nerdctl exec "$container" systemctl --failed --no-pager >&2 || true
  exit 1
fi
EOF
  vm_shell nerdctl exec "$CONTAINER" /work/ci/vm/in-container.sh prepare
done
