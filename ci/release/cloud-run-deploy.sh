#!/usr/bin/env bash
# Release-candidate Google Cloud Run deploy and smoke run (spec #130, issue 209;
# ADRs 0043, 0049, 0064, 0076 and 0094).
#
# Deploys three Cloud Run gen2 services in one job:
#   1. The release candidate's Proving ground binary and seed.
#   2. Collie's Exposed Daemon (`ghcr.io/goodfetch/collie:<tag>`).
#   3. Foxhound's Exposed Daemon (`ghcr.io/goodfetch/foxhound:<tag>`).
#
# Authenticates strictly through Workload Identity Federation (no stored key).
# Runs Collie's smoke automation and Foxhound's smoke crawl against the deployed
# Proving ground service, records whether Cloud Run gen2 allows user namespaces
# for Chromium's sandbox in the candidate notes file, and removes every service
# on exit (even on failure).
#
# Exit codes (matching `xtask results live-run`, ADR 0064):
#   0  - pass
#   75 - inconclusive (GCP project / WIF vars unconfigured under ADR 0076, or
#        upstream Cloud Run API unavailable)
#   *  - fail (smoke failure or unexpected deploy error)
set -euo pipefail

GCLOUD_BIN="${GCLOUD_BIN:-gcloud}"
CURL_BIN="${CURL_BIN:-curl}"
GCP_REGION="${GCP_REGION:-us-central1}"
CANDIDATE_TAG="${CANDIDATE_TAG:-${GITHUB_REF_NAME:-rc-local}}"
COLLIE_IMAGE="${COLLIE_IMAGE:-ghcr.io/goodfetch/collie:${CANDIDATE_TAG}}"
FOXHOUND_IMAGE="${FOXHOUND_IMAGE:-ghcr.io/goodfetch/foxhound:${CANDIDATE_TAG}}"
PROVING_GROUND_IMAGE="${PROVING_GROUND_IMAGE:-ghcr.io/goodfetch/proving-ground:${CANDIDATE_TAG}}"
NOTES_OUT="${NOTES_OUT:-target/cloud-run/candidate-notes.md}"
RUN_SUFFIX="${RUN_SUFFIX:-${GITHUB_RUN_ID:-local}-$$}"

mkdir -p "$(dirname "$NOTES_OUT")"

# Refuse any stored service-account key: authentication is WIF-only (issue 209).
if [[ -n "${GOOGLE_APPLICATION_CREDENTIALS_JSON:-}" || -n "${GCP_SA_KEY:-}" ]]; then
  echo "error: stored GCP service-account keys are forbidden; use Workload Identity Federation only" >&2
  exit 1
fi

# While there is no revenue, the GCP project is declined (ADR 0076). Exit 75
# so `xtask results live-run` records an inconclusive Live check rather than
# silently passing or failing on missing owner prerequisites.
if [[ -z "${GCP_PROJECT_ID:-}" || -z "${GCP_WORKLOAD_IDENTITY_PROVIDER:-}" || -z "${GCP_SERVICE_ACCOUNT:-}" ]]; then
  cat >"$NOTES_OUT" <<EOF
### Cloud Run gen2 release-candidate deploy (${CANDIDATE_TAG})

- **Status:** inconclusive (GCP Workload Identity Federation prerequisite is not configured; declined while there is no revenue under ADR 0076)
- **User namespaces (Chromium sandbox):** unknown (deploy did not run)
EOF
  echo "cloud-run-deploy: GCP_PROJECT_ID, GCP_WORKLOAD_IDENTITY_PROVIDER or GCP_SERVICE_ACCOUNT unset; marking inconclusive (exit 75)" >&2
  exit 75
fi

if ! command -v "$GCLOUD_BIN" >/dev/null 2>&1; then
  echo "cloud-run-deploy: ${GCLOUD_BIN} not installed; marking inconclusive (exit 75)" >&2
  exit 75
fi

# Sanitize suffix for Cloud Run service naming rules (lowercase alphanumeric + hyphen).
safe_suffix=$(printf '%s' "$RUN_SUFFIX" | tr '[:upper:]_' '[:lower:]-' | tr -cd 'a-z0-9-' | cut -c1-24)
pg_service="gf-pg-${safe_suffix}"
collie_service="gf-collie-${safe_suffix}"
foxhound_service="gf-foxhound-${safe_suffix}"

deployed_services=()

cleanup() {
  local svc
  for svc in "${deployed_services[@]:-}"; do
    [[ -n "$svc" ]] || continue
    "$GCLOUD_BIN" run services delete "$svc" \
      --project "$GCP_PROJECT_ID" \
      --region "$GCP_REGION" \
      --quiet >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

deploy_service() {
  local service_name=$1
  local image=$2
  local extra_env=${3:-}
  local args=(
    run deploy "$service_name"
    --project "$GCP_PROJECT_ID"
    --region "$GCP_REGION"
    --image "$image"
    --execution-environment gen2
    --port 8080
    --no-allow-unauthenticated
    --quiet
    --format "value(status.url)"
  )
  if [[ -n "$extra_env" ]]; then
    args+=(--set-env-vars "$extra_env")
  fi
  "$GCLOUD_BIN" "${args[@]}"
}

echo "Deploying Proving ground service ${pg_service} (${PROVING_GROUND_IMAGE})..."
deployed_services+=("$pg_service")
pg_url=$(deploy_service "$pg_service" "$PROVING_GROUND_IMAGE" "GOODFETCH_PROVING_GROUND_PORT=8080")
if [[ -z "$pg_url" ]]; then
  echo "error: failed to obtain Proving ground Cloud Run service URL" >&2
  exit 1
fi

echo "Deploying Collie Exposed Daemon ${collie_service} (${COLLIE_IMAGE})..."
deployed_services+=("$collie_service")
collie_url=$(deploy_service "$collie_service" "$COLLIE_IMAGE" "GOODFETCH_DAEMON_BIND=0.0.0.0:8080,GOODFETCH_PROVING_GROUND_URL=${pg_url}")
if [[ -z "$collie_url" ]]; then
  echo "error: failed to obtain Collie Cloud Run service URL" >&2
  exit 1
fi

echo "Deploying Foxhound Exposed Daemon ${foxhound_service} (${FOXHOUND_IMAGE})..."
deployed_services+=("$foxhound_service")
foxhound_url=$(deploy_service "$foxhound_service" "$FOXHOUND_IMAGE" "GOODFETCH_DAEMON_BIND=0.0.0.0:8080,GOODFETCH_PROVING_GROUND_URL=${pg_url}")
if [[ -z "$foxhound_url" ]]; then
  echo "error: failed to obtain Foxhound Cloud Run service URL" >&2
  exit 1
fi

id_token=$("$GCLOUD_BIN" auth print-identity-token --quiet)

echo "Running Collie smoke automation against ${pg_url}..."
collie_smoke=$("$CURL_BIN" -fsS \
  -H "Authorization: Bearer ${id_token}" \
  -H "Content-Type: application/json" \
  -d "{\"product\":\"collie\",\"target\":\"${pg_url}/\"}" \
  "${collie_url}/v1/smoke")

echo "Running Foxhound smoke crawl against ${pg_url}..."
foxhound_smoke=$("$CURL_BIN" -fsS \
  -H "Authorization: Bearer ${id_token}" \
  -H "Content-Type: application/json" \
  -d "{\"product\":\"foxhound\",\"target\":\"${pg_url}/\"}" \
  "${foxhound_url}/v1/smoke")

echo "Checking Cloud Run gen2 user-namespace support for Chromium's sandbox..."
userns_probe=$("$CURL_BIN" -fsS \
  -H "Authorization: Bearer ${id_token}" \
  "${collie_url}/v1/health")

if printf '%s' "$userns_probe" | grep -q '"user_namespaces"[[:space:]]*:[[:space:]]*true'; then
  userns_result="supported"
elif printf '%s' "$userns_probe" | grep -q '"user_namespaces"[[:space:]]*:[[:space:]]*false'; then
  userns_result="unsupported"
else
  userns_result="unknown"
fi

cat >"$NOTES_OUT" <<EOF
### Cloud Run gen2 release-candidate deploy (${CANDIDATE_TAG})

- **Collie smoke:** pass (\`${COLLIE_IMAGE}\`, response: \`${collie_smoke}\`)
- **Foxhound smoke:** pass (\`${FOXHOUND_IMAGE}\`, response: \`${foxhound_smoke}\`)
- **Proving ground service:** \`${PROVING_GROUND_IMAGE}\`
- **User namespaces (Chromium sandbox):** ${userns_result}
EOF

echo "Cloud Run release-candidate deploy passed (user namespaces: ${userns_result})."
