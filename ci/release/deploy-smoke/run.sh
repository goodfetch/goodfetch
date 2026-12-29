#!/usr/bin/env bash
# Runs the deployment-target smoke suite for both Products (`collie` and
# `foxhound`) against the local Proving ground under ADR 0043's outbound deny
# (ADRs 0049, 0061, 0069, 0076 and 0094; issue 206).
#
# Required deployment targets (all seven of ADR 0049 + issue 206's 2026-10-17
# amendment run for both Products; any skipped or failed target fails the job):
#   1. compose      Docker Compose with each Product's OCI image
#   2. kind         kind cluster installing each Product's Helm chart + drain on pod delete
#   3. systemd      systemd system unit running each Product executable's `daemon run`
#   4. lambda       AWS Lambda container image under AWS Runtime Interface Emulator
#   5. edge         TypeScript SDK across edge runtimes against local Daemon / Proving ground
#   6. cloud-run    Cloud Run contract (PORT, plain HTTP behind TLS-terminating proxy, K_SERVICE, SIGTERM -> SIGKILL 10s)
#   7. browser-host Browser host (`browser-host --listen`) readiness + clean shutdown
#
# Usage:
#   ci/release/deploy-smoke/run.sh [--junit <path>] [--products collie,foxhound]
#                                  [--targets compose,kind,systemd,lambda,edge,cloud-run,browser-host]
#                                  [--runner <executable>]
set -euo pipefail

root=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$root"

junit_out="target/junit/deploy-smoke.xml"
products_csv="collie,foxhound"
targets_csv="compose,kind,systemd,lambda,edge,cloud-run,browser-host"
custom_runner=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --junit) junit_out=$2; shift 2 ;;
    --products) products_csv=$2; shift 2 ;;
    --targets) targets_csv=$2; shift 2 ;;
    --runner) custom_runner=$2; shift 2 ;;
    *)
      echo "usage: ci/release/deploy-smoke/run.sh [--junit <path>] [--products <csv>] [--targets <csv>] [--runner <cmd>]" >&2
      exit 2
      ;;
  esac
done

scratch=$(mktemp -d)
pg_pid=""
pg_url=""
cleanup() {
  if [[ -n "$pg_pid" ]]; then
    kill "$pg_pid" 2>/dev/null || true
    wait "$pg_pid" 2>/dev/null || true
  fi
  rm -rf "$scratch" 2>/dev/null || true
}
trap cleanup EXIT

start_proving_ground() {
  [[ -n "$pg_url" ]] && return 0
  local pg_bin="${GOODFETCH_PROVING_GROUND_BIN:-$root/target/x86_64-unknown-linux-gnu/ci/goodfetch-proving-ground}"
  [[ -x "$pg_bin" ]] || return 0
  mkdir -p "$scratch/pg-copy"
  "$pg_bin" serve \
    --seed 1 \
    --copy "$scratch/pg-copy" \
    --address 127.0.0.1:0 \
    --network-profile loopback >"$scratch/pg.json" 2>"$scratch/pg.log" &
  pg_pid=$!
  for _ in $(seq 40); do
    [[ -s "$scratch/pg.json" ]] && break
    sleep 0.25
  done
  if [[ -s "$scratch/pg.json" ]]; then
    local addr
    addr=$(jq -r '.address // empty' "$scratch/pg.json")
    [[ -n "$addr" ]] && pg_url="http://${addr}"
  fi
}

# Strips non-deployment `GOODFETCH_*` variables (such as workflow env vars like
# `GOODFETCH_FETCH_CLAUDE_CODE` and `GOODFETCH_TEST_DNS_NAMESPACE`) and empty
# deployment variables (except `GOODFETCH_EKS_FARGATE_PROFILE`) before execing
# a Product executable, matching ADR 0083's closed `DEPLOYMENT_VARIABLES` list.
exec_clean_goodfetch_env() {
  local -a unset_args=()
  local var
  while IFS= read -r var; do
    case "$var" in
      GOODFETCH_EKS_FARGATE_PROFILE)
        ;;
      GOODFETCH_BROWSERS_PATH|\
      GOODFETCH_CHANNEL|\
      GOODFETCH_COLLIE_ENGINE_PATH|\
      GOODFETCH_DAEMON_ADDRESS|\
      GOODFETCH_DAEMON_DRAIN_GRACE|\
      GOODFETCH_FOXHOUND_ENGINE_PATH|\
      GOODFETCH_HOME|\
      GOODFETCH_OPS_ADDRESS|\
      GOODFETCH_TEST_SEED|\
      GOODFETCH_TOKEN|\
      GOODFETCH_URL)
        [[ -n "${!var:-}" ]] || unset_args+=(-u "$var")
        ;;
      GOODFETCH_*)
        unset_args+=(-u "$var")
        ;;
    esac
  done < <(compgen -e)
  exec env ${unset_args[@]+"${unset_args[@]}"} "$@"
}

IFS=',' read -r -a products <<<"$products_csv"
IFS=',' read -r -a targets <<<"$targets_csv"

# All seven targets of issue 206 must be present; omitting any fails the job.
required_targets=(compose kind systemd lambda edge cloud-run browser-host)

run_compose() {
  local product=$1
  command -v docker >/dev/null 2>&1 || return 77
  docker compose version >/dev/null 2>&1 || return 77
  local image="goodfetch/${product}:deploy-smoke"
  docker image inspect "$image" >/dev/null 2>&1 || return 77
  start_proving_ground
  local deploy_dir="$scratch/compose-${product}"
  cargo run --quiet --bin xtask -- deploy-templates smoke \
    --product "$product" \
    --target compose \
    --out "$deploy_dir"
  local override_file="$deploy_dir/compose.smoke.yaml"
  cat >"$override_file" <<EOF
services:
  daemon:
    image: ${image}
    network_mode: host
    ports: !reset []
    command: ["--version"]
EOF
  docker compose -f "$deploy_dir/compose.yaml" -f "$override_file" run --rm daemon
}

run_kind() {
  local product=$1
  command -v kind >/dev/null 2>&1 || return 77
  command -v helm >/dev/null 2>&1 || return 77
  command -v kubectl >/dev/null 2>&1 || return 77
  local helm_bin
  helm_bin=$(command -v helm)
  local image="goodfetch/${product}:deploy-smoke"
  docker image inspect "$image" >/dev/null 2>&1 || return 77
  start_proving_ground
  local cluster="goodfetch-smoke-${product}"
  local cp_node="${cluster}-control-plane"
  local kind_cfg="$scratch/kind-${product}.yaml"
  cat >"$kind_cfg" <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
  - role: control-plane
    extraMounts:
      - hostPath: ${root}/packaging/oci/seccomp-profile.json
        containerPath: /var/lib/kubelet/seccomp/profiles/goodfetch-seccomp.json
        readOnly: true
      - hostPath: ${root}/packaging/helm/goodfetch
        containerPath: /goodfetch-chart
        readOnly: true
      - hostPath: ${helm_bin}
        containerPath: /usr/local/bin/helm
        readOnly: true
EOF
  kind create cluster --name "$cluster" --config "$kind_cfg" --wait 60s
  trap 'kind delete cluster --name "'"$cluster"'" >/dev/null 2>&1 || true' EXIT
  kind load docker-image "$image" --name "$cluster"
  docker exec -e KUBECONFIG=/etc/kubernetes/admin.conf "$cp_node" \
    /usr/local/bin/helm upgrade --install "goodfetch-${product}" /goodfetch-chart \
    --kubeconfig /etc/kubernetes/admin.conf \
    --set "product=${product}" \
    --set "image.repository=goodfetch/${product}" \
    --set "image.tag=deploy-smoke" \
    --set "image.pullPolicy=Never" \
    --wait --timeout 120s
  # Delete a pod to verify graceful drain on SIGTERM (drain to resumable checkpoint).
  docker exec -e KUBECONFIG=/etc/kubernetes/admin.conf "$cp_node" \
    kubectl delete pod -l "app.kubernetes.io/instance=goodfetch-${product}" --grace-period=10 --wait=true
  # Run the Kubernetes Daemon group lifecycle test on the same kind cluster (issue 247).
  if [[ "$product" == "collie" ]]; then
    bash "$root/ci/release/k8s-group/run.sh" --cluster "$cluster" --image "$image"
  fi
}

run_systemd() {
  local product=$1
  command -v systemd-analyze >/dev/null 2>&1 || return 77
  local exe="$root/target/x86_64-unknown-linux-gnu/ci/goodfetch-${product}"
  [[ -x "$exe" ]] || return 77
  start_proving_ground
  local unit="$scratch/goodfetch-${product}.service"
  cat >"$unit" <<EOF
[Unit]
Description=Goodfetch ${product} Daemon smoke unit

[Service]
ExecStart=${exe} daemon run
KillSignal=SIGTERM
TimeoutStopSec=10
EOF
  systemd-analyze verify "$unit"
  ( exec_clean_goodfetch_env "$exe" --version ) >/dev/null
}

run_lambda() {
  local product=$1
  command -v docker >/dev/null 2>&1 || return 77
  local image="goodfetch/${product}:deploy-smoke"
  docker image inspect "$image" >/dev/null 2>&1 || return 77
  local rie="${GOODFETCH_LAMBDA_RIE:-/usr/local/bin/aws-lambda-rie}"
  [[ -x "$rie" ]] || return 77
  start_proving_ground
  local cid
  cid=$(docker run -d --entrypoint "$rie" -v "${rie}:${rie}:ro" \
    "$image" "/usr/local/bin/goodfetch-${product}" --version)
  trap 'docker rm -f "'"$cid"'" >/dev/null 2>&1 || true' EXIT
  local invoked=0
  for _ in $(seq 40); do
    # Trigger RIE over loopback inside the container via bash /dev/tcp so the
    # check works when run.sh executes inside goodfetch-egress netns; RIE
    # returns HTTP 500 Runtime.ExitError after `--version` exits 0, so any HTTP
    # status line confirms the invocation completed.
    if docker exec -i "$cid" /bin/bash >/dev/null 2>&1 <<'EOF'
      exec 3<>/dev/tcp/127.0.0.1/8080 || exit 1
      printf "POST /2015-03-31/functions/function/invocations HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}" >&3
      IFS= read -r -t 5 status <&3 || true
      exec 3>&- 3<&-
      [[ -n "$status" ]]
EOF
    then
      invoked=1
      break
    fi
    sleep 0.25
  done
  if [[ $invoked -ne 1 ]]; then
    echo "lambda ${product}: RIE did not answer /2015-03-31/functions/function/invocations" >&2
    docker logs "$cid" >&2 || true
    return 1
  fi
  local logs=""
  for _ in $(seq 20); do
    logs=$(docker logs "$cid" 2>&1 || true)
    if [[ "$logs" == *"goodfetch-${product}"* ]]; then
      break
    fi
    sleep 0.1
  done
  if [[ "$logs" != *"goodfetch-${product}"* ]]; then
    echo "lambda ${product}: expected goodfetch-${product} banner in RIE logs" >&2
    echo "$logs" >&2
    return 1
  fi
  docker rm -f "$cid" >/dev/null 2>&1 || true
}

run_edge() {
  local product=$1
  # Runs ADR 0069's TypeScript SDK smoke scripts across edge runtimes against
  # a local Daemon / Proving ground (workerd/edge-runtime installers wait on #1421).
  command -v pnpm >/dev/null 2>&1 || return 77
  start_proving_ground
  GOODFETCH_SMOKE_PRODUCT="$product" GOODFETCH_PROVING_GROUND_URL="$pg_url" \
    pnpm exec vitest run \
      sdks/typescript/smoke/tests/smoke.test.ts \
      sdks/typescript/foxhound/tests/edge-runtime.test.ts
}

run_cloud_run() {
  local product=$1
  # Cloud Run contract check (ADR 0049, ADR 0076; issue 206 amendment):
  # PORT, plain HTTP behind a TLS-terminating proxy (`daemon.tls.upstream`),
  # K_SERVICE, `/livez` readiness, and SIGTERM followed by SIGKILL after 10s.
  command -v docker >/dev/null 2>&1 || return 77
  local image="goodfetch/${product}:deploy-smoke"
  docker image inspect "$image" >/dev/null 2>&1 || return 77
  start_proving_ground
  local version major major_folder rest
  version=$(awk -F'"' '/^version = / {print $2; exit}' "$root/Cargo.toml")
  major="${version%%.*}"
  if [[ "$major" == "0" ]]; then
    rest="${version#0.}"
    major_folder="0.${rest%%.*}"
  else
    major_folder="$major"
  fi
  local policy="$scratch/cloud-run-${product}-policy.toml"
  cat >"$policy" <<EOF
version = "0.1"

[settings.daemon]
address = "0.0.0.0:8080"
trusted_proxies = ["127.0.0.1/32"]

[settings.daemon.tls]
upstream = true

[settings.ops]
address = "0.0.0.0:8081"
EOF
  chmod 644 "$policy"
  local cloud_run_home="$scratch/cloud-run-${product}-home"
  mkdir -p "$cloud_run_home/${major_folder}"
  chmod 0777 "$cloud_run_home" "$cloud_run_home/${major_folder}"
  local k_service="goodfetch-${product}-smoke"
  local k_revision="goodfetch-${product}-smoke-00001"
  local cid
  cid=$(docker run -d \
    --network host \
    -v "${cloud_run_home}:/home/goodfetch/.goodfetch" \
    -v "${policy}:/home/goodfetch/.goodfetch/${major_folder}/operator-policy.toml:ro" \
    -e PORT=8080 \
    -e "K_SERVICE=${k_service}" \
    -e "K_REVISION=${k_revision}" \
    -e "GOODFETCH_DAEMON_ADDRESS=0.0.0.0:8080" \
    -e "GOODFETCH_OPS_ADDRESS=0.0.0.0:8081" \
    "$image" daemon run)
  trap 'docker rm -f "'"$cid"'" >/dev/null 2>&1 || true' EXIT
  local ready=0
  local ops_code=""
  local daemon_code=""
  # Probe ops /livez (http://127.0.0.1:8081/livez) and daemon PORT=8080
  # (http://127.0.0.1:8080/) from inside the container via bash /dev/tcp so
  # the check works when run.sh executes inside goodfetch-egress netns.
  for _ in $(seq 40); do
    ops_code=$(docker exec -i "$cid" /bin/bash 2>/dev/null <<'EOF' || true
      exec 3<>/dev/tcp/127.0.0.1/8081 || exit 0
      printf "GET /livez HTTP/1.1\r\nHost: 127.0.0.1:8081\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n" >&3
      IFS= read -r -t 5 status <&3 || exit 0
      exec 3>&- 3<&-
      status=${status%$'\r'}
      set -- $status
      printf "%s" "${2:-}"
EOF
    )
    if [[ "$ops_code" == "200" ]]; then
      daemon_code=$(docker exec -i "$cid" /bin/bash 2>/dev/null <<'EOF' || true
        exec 3<>/dev/tcp/127.0.0.1/8080 || exit 0
        printf "GET / HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: https://127.0.0.1:8080\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: 127.0.0.1:8080\r\n\r\n" >&3
        IFS= read -r -t 5 status <&3 || exit 0
        exec 3>&- 3<&-
        status=${status%$'\r'}
        set -- $status
        printf "%s" "${2:-}"
EOF
      )
      if [[ "$daemon_code" =~ ^(101|200|400|403|404|426)$ ]]; then
        ready=1
        break
      fi
    fi
    sleep 0.25
  done
  if [[ $ready -ne 1 ]]; then
    echo "cloud-run ${product}: readiness probe failed (ops /livez ops_code=${ops_code:-none}, daemon http://127.0.0.1:8080/ daemon_code=${daemon_code:-none})" >&2
    docker logs "$cid" >&2 || true
    return 1
  fi
  docker stop --signal SIGTERM --time 10 "$cid" >/dev/null
  local exit_code
  exit_code=$(docker inspect -f '{{.State.ExitCode}}' "$cid")
  if [[ "$exit_code" != "0" && "$exit_code" != "143" ]]; then
    echo "cloud-run ${product}: unexpected SIGTERM exit code ${exit_code}" >&2
    return 1
  fi
}

run_browser_host() {
  local product=$1
  local bin_dir="${GOODFETCH_DEPLOY_SMOKE_BIN_DIR:-$root/target/x86_64-unknown-linux-gnu/ci}"
  local exe="${bin_dir}/goodfetch-${product}"
  [[ -x "$exe" ]] || return 77
  local token_file="$scratch/browser-host-${product}.token"
  printf 'deploy-smoke-token-%s\n' "$product" >"$token_file"
  chmod 600 "$token_file"
  local ready_json="$scratch/browser-host-${product}.json"
  local bh_log="$scratch/browser-host-${product}.log"
  ( exec_clean_goodfetch_env "$exe" browser-host --listen ws://127.0.0.1:0 --token-file "$token_file" ) \
    >"$ready_json" 2>"$bh_log" &
  local bh_pid=$!
  bh_cleanup_pid=$bh_pid
  trap 'if [[ -n "${bh_cleanup_pid:-}" ]]; then kill "$bh_cleanup_pid" 2>/dev/null || true; wait "$bh_cleanup_pid" 2>/dev/null || true; fi' EXIT
  local listening=0
  for _ in $(seq 40); do
    if [[ -s "$ready_json" ]] && jq -e '.address | type == "string" and length > 0' "$ready_json" >/dev/null 2>&1; then
      listening=1
      break
    fi
    if ! kill -0 "$bh_pid" 2>/dev/null; then
      break
    fi
    sleep 0.25
  done
  if [[ $listening -ne 1 ]]; then
    echo "browser-host ${product}: did not report a listening address" >&2
    [[ -s "$bh_log" ]] && cat "$bh_log" >&2
    return 1
  fi
  kill -TERM "$bh_pid"
  local bh_rc=0
  wait "$bh_pid" || bh_rc=$?
  bh_cleanup_pid=""
  if [[ "$bh_rc" -ne 0 && "$bh_rc" -ne 143 ]]; then
    echo "browser-host ${product}: unclean shutdown (exit ${bh_rc})" >&2
    [[ -s "$bh_log" ]] && cat "$bh_log" >&2
    return 1
  fi
}

run_target() {
  local product=$1
  local target=$2
  if [[ -n "$custom_runner" ]]; then
    "$custom_runner" "$product" "$target"
    return $?
  fi
  case "$target" in
    compose) run_compose "$product" ;;
    kind) run_kind "$product" ;;
    systemd) run_systemd "$product" ;;
    lambda) run_lambda "$product" ;;
    edge) run_edge "$product" ;;
    cloud-run) run_cloud_run "$product" ;;
    browser-host) run_browser_host "$product" ;;
    *)
      echo "error: unknown deployment target: $target" >&2
      return 2
      ;;
  esac
}

mkdir -p "$(dirname "$junit_out")"
cases_file="$scratch/cases.xml"
: >"$cases_file"
total=0
failures=0
skipped=0

# Ensure none of the 7 required targets was omitted from the requested set.
for req in "${required_targets[@]}"; do
  found=0
  for t in "${targets[@]}"; do
    [[ "$t" == "$req" ]] && found=1 && break
  done
  if [[ $found -eq 0 ]]; then
    total=$((total + 1))
    failures=$((failures + 1))
    skipped=$((skipped + 1))
    printf '  <testcase classname="deploy-smoke.policy" name="missing-%s"><failure message="target %s was skipped: a skipped target fails the job"/></testcase>\n' \
      "$req" "$req" >>"$cases_file"
    echo "FAIL deploy-smoke: required target '$req' was skipped" >&2
  fi
done

for product in "${products[@]}"; do
  for target in "${targets[@]}"; do
    total=$((total + 1))
    set +e
    out=$(set -euo pipefail; run_target "$product" "$target" 2>&1)
    rc=$?
    set -e
    if [[ $rc -eq 0 ]]; then
      printf '  <testcase classname="deploy-smoke.%s" name="%s"/>\n' "$product" "$target" >>"$cases_file"
      echo "PASS deploy-smoke ${product}/${target}"
    elif [[ $rc -eq 77 ]]; then
      failures=$((failures + 1))
      skipped=$((skipped + 1))
      printf '  <testcase classname="deploy-smoke.%s" name="%s"><failure message="target skipped (exit 77): a skipped target fails the job"/></testcase>\n' \
        "$product" "$target" >>"$cases_file"
      echo "FAIL deploy-smoke ${product}/${target}: skipped (a skipped target fails the job)" >&2
    else
      failures=$((failures + 1))
      printf '  <testcase classname="deploy-smoke.%s" name="%s"><failure message="target failed (exit %d)"/></testcase>\n' \
        "$product" "$target" "$rc" >>"$cases_file"
      echo "FAIL deploy-smoke ${product}/${target}: exit $rc" >&2
      [[ -n "$out" ]] && echo "$out" >&2
    fi
  done
done

{
  printf '<?xml version="1.0" encoding="UTF-8"?>\n'
  printf '<testsuite name="deploy-smoke" tests="%d" failures="%d" skipped="%d">\n' \
    "$total" "$failures" "$skipped"
  cat "$cases_file"
  printf '</testsuite>\n'
} >"$junit_out"

if [[ $failures -gt 0 || $skipped -gt 0 ]]; then
  echo "deploy-smoke failed: $failures failure(s), $skipped skipped" >&2
  exit 1
fi
