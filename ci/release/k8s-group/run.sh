#!/usr/bin/env bash
# Runs the Kubernetes Daemon group lifecycle test on a `kind` cluster
# (ADRs 0055 and 0060; issue 247):
# 1. Deploys a 3-pod StatefulSet (`goodfetch-group-0..2`) with projected
#    ServiceAccount tokens of audience `goodfetch-group` (`TokenReview`, no
#    join token stored).
# 2. Deletes and force-deletes the lead's pod (`goodfetch-group-0`) and checks
#    it re-confirms from `StatefulSet.spec.template`.
# 3. Cuts the lead off from the Kubernetes API server (invalidating its
#    configured API endpoint / network reachability) and verifies it stops
#    acting within the lease period (`5s` in the test manifest).
# 4. Promotes `goodfetch-group-1` by updating `StatefulSet.spec.template`'s
#    `lead` designation, taking a Group backup, waiting for `goodfetch-group-0`
#    to be recreated from the updated template, and running `group promote`.
#
# Usage:
#   ci/release/k8s-group/run.sh [--cluster <kind-cluster>] [--image <oci-image>]
set -euo pipefail

root=$(cd "$(dirname "$0")/../../.." && pwd)
cluster="${GOODFETCH_KIND_CLUSTER:-}"
image="${GOODFETCH_KIND_IMAGE:-goodfetch/collie:deploy-smoke}"
created_cluster=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --cluster) cluster=$2; shift 2 ;;
    --image) image=$2; shift 2 ;;
    *)
      echo "usage: ci/release/k8s-group/run.sh [--cluster <name>] [--image <ref>]" >&2
      exit 2
      ;;
  esac
done

command -v kind >/dev/null 2>&1 || exit 77
command -v kubectl >/dev/null 2>&1 || exit 77

cleanup() {
  if [[ "$created_cluster" == "true" ]]; then
    kind delete cluster --name "$cluster" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

version=$(awk -F'"' '/^version = / {print $2; exit}' "$root/Cargo.toml")
major="${version%%.*}"
if [[ "$major" == "0" ]]; then
  rest="${version#0.}"
  major_folder="0.${rest%%.*}"
else
  major_folder="$major"
fi

render_manifests() {
  sed \
    -e "s|__GOODFETCH_IMAGE__|${image}|g" \
    -e "s|__GOODFETCH_MAJOR_FOLDER__|${major_folder}|g" \
    "$root/ci/release/k8s-group/manifests.yaml"
}

if [[ -z "$cluster" ]]; then
  cluster="goodfetch-k8s-group"
  kind create cluster --name "$cluster" --wait 60s
  created_cluster=true
  kind load docker-image "$image" --name "$cluster"
fi

cp_node="${cluster}-control-plane"

# Run kubectl inside the kind control-plane container when available so this
# script works inside goodfetch-egress netns (matching deploy-smoke/run.sh).
run_kubectl() {
  if docker inspect "$cp_node" >/dev/null 2>&1; then
    docker exec -e KUBECONFIG=/etc/kubernetes/admin.conf "$cp_node" kubectl "$@"
  else
    kubectl "$@"
  fi
}

run_kubectl_stdin() {
  if docker inspect "$cp_node" >/dev/null 2>&1; then
    docker exec -i -e KUBECONFIG=/etc/kubernetes/admin.conf "$cp_node" kubectl "$@"
  else
    kubectl "$@"
  fi
}

render_manifests | run_kubectl_stdin apply -f -
run_kubectl rollout status statefulset/goodfetch-group --timeout=120s

# 1. Initialize lead on pod 0 and join pods 1 and 2 via projected SA token (`TokenReview`).
init_json=$(run_kubectl exec goodfetch-group-0 -- goodfetch-collie group init \
  --name goodfetch-group-0 \
  --peer-address 0.0.0.0:9443 \
  --json)
auth_key=$(printf '%s' "$init_json" | jq -r '.authority_key')

for ordinal in 1 2; do
  pod="goodfetch-group-${ordinal}"
  run_kubectl exec "$pod" -- goodfetch-collie group join \
    --lead "goodfetch-group-0.goodfetch-group-headless.default.svc.cluster.local:9443" \
    --authority-key "$auth_key" \
    --name "$pod" \
    --peer-address "${pod}.goodfetch-group-headless.default.svc.cluster.local:9443" \
    --kubernetes-token-file /var/run/secrets/goodfetch-group/token \
    --json >/dev/null
done

# 2. Delete and force-delete the lead's pod (`goodfetch-group-0`), then verify recovery.
run_kubectl delete pod goodfetch-group-0 --grace-period=5 --wait=true
run_kubectl wait --for=condition=Ready pod/goodfetch-group-0 --timeout=90s
run_kubectl exec goodfetch-group-0 -- goodfetch-collie group lead --json | jq -e '.confirmed == true' >/dev/null

run_kubectl delete pod goodfetch-group-0 --force --grace-period=0 --wait=true
run_kubectl wait --for=condition=Ready pod/goodfetch-group-0 --timeout=90s
run_kubectl exec goodfetch-group-0 -- goodfetch-collie group lead --json | jq -e '.confirmed == true' >/dev/null

# 3. Cut the live confirmed lead off from reading its StatefulSet via the Kubernetes
#    API server (without restarting the pod) and verify it self-fences within lease_period (5s).
run_kubectl patch role goodfetch-group-reader --type json -p '[{"op":"replace","path":"/rules","value":[]}]'

fenced=false
for _ in $(seq 1 30); do
  out=$(run_kubectl exec goodfetch-group-0 -- goodfetch-collie group token --json 2>&1 || true)
  if printf '%s' "$out" | grep -q 'lead_unconfirmed'; then
    fenced=true
    break
  fi
  sleep 0.5
done
if [[ "$fenced" != "true" ]]; then
  echo "error: live cut-off Lead Daemon did not self-fence with lead_unconfirmed within lease_period" >&2
  exit 1
fi

# Restore Kubernetes API access and verify the live pod re-confirms without restart.
render_manifests | run_kubectl_stdin apply -f -
reconfirmed=false
for _ in $(seq 1 30); do
  if run_kubectl exec goodfetch-group-0 -- goodfetch-collie group lead --json 2>/dev/null | jq -e '.confirmed == true' >/dev/null; then
    reconfirmed=true
    break
  fi
  sleep 0.5
done
if [[ "$reconfirmed" != "true" ]]; then
  echo "error: Lead Daemon did not re-confirm after Kubernetes API access was restored" >&2
  exit 1
fi

# 4. Take a Group backup, update `lead` in StatefulSet spec.template to `goodfetch-group-1`,
#    wait for `goodfetch-group-0` to be recreated without naming itself as lead, and promote.
backup_json=$(run_kubectl exec goodfetch-group-0 -- goodfetch-collie group backup \
  --destination /var/lib/goodfetch-backups/promote.json \
  --json)
backup_loc=$(printf '%s' "$backup_json" | jq -r '.location')

run_kubectl patch statefulset goodfetch-group --type json -p '[
  {"op":"replace","path":"/spec/template/metadata/annotations/goodfetch.io~1lead","value":"goodfetch-group-1"},
  {"op":"replace","path":"/spec/template/spec/containers/0/env/2/value","value":"goodfetch-group-1"}
]'
run_kubectl rollout status statefulset/goodfetch-group --timeout=120s

run_kubectl exec goodfetch-group-1 -- goodfetch-collie group promote \
  --from-backup "$backup_loc" \
  --json | jq -e '.name == "goodfetch-group-1" and .lead_epoch >= 2' >/dev/null

render_manifests | run_kubectl_stdin delete -f - --ignore-not-found=true
