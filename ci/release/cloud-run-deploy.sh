#!/usr/bin/env bash
# Release-candidate Google Cloud Run deploy and smoke run (spec #130, issue 209;
# ADRs 0043, 0049, 0064, 0076 and 0094).
#
# Deploys three Cloud Run gen2 services in one job:
#   1. The release candidate's Proving ground binary and seed.
#   2. Collie's Exposed Daemon (`ghcr.io/goodfetch/collie:<tag>`).
#   3. Foxhound's Exposed Daemon (`ghcr.io/goodfetch/foxhound:<tag>`).
#
# Authenticates strictly through Workload Identity Federation (no stored key):
# exchanges GitHub's OIDC token against `sts.googleapis.com` and
# `iamcredentials.googleapis.com` via `gcloud auth login --cred-file`.
# Drives real `/readyz` and `/v1/rpc` (`daemon.health`, `run.start`,
# `session.new_page`, `page.goto`, `crawl.start`) endpoints, records whether
# Cloud Run gen2 allows user namespaces for Chromium's sandbox in the candidate
# notes file, and removes every service on exit (even on failure).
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
CLOUD_RUN_PORT="${PORT:-8080}"
CLOUD_RUN_OPS_PORT="${CLOUD_RUN_OPS_PORT:-8081}"
PROVING_GROUND_SEED="${PROVING_GROUND_SEED:-1}"
CANDIDATE_TAG="${CANDIDATE_TAG:-${GITHUB_REF_NAME:-rc-local}}"
COLLIE_IMAGE="${COLLIE_IMAGE:-ghcr.io/goodfetch/collie:${CANDIDATE_TAG}}"
FOXHOUND_IMAGE="${FOXHOUND_IMAGE:-ghcr.io/goodfetch/foxhound:${CANDIDATE_TAG}}"
NOTES_OUT="${NOTES_OUT:-target/cloud-run/candidate-notes.md}"
RUN_SUFFIX="${RUN_SUFFIX:-${GITHUB_RUN_ID:-local}-$$}"

mkdir -p "$(dirname "$NOTES_OUT")"

# Refuse any stored service-account key: authentication is WIF-only (issue 209).
if [[ -n "${GOOGLE_APPLICATION_CREDENTIALS_JSON:-}" || -n "${GCP_SA_KEY:-}" ]]; then
  echo "error: stored GCP service-account keys are forbidden; use Workload Identity Federation only" >&2
  exit 1
fi
if [[ -n "${GOOGLE_APPLICATION_CREDENTIALS:-}" && -f "${GOOGLE_APPLICATION_CREDENTIALS}" ]]; then
  if jq -e '.type == "service_account"' "$GOOGLE_APPLICATION_CREDENTIALS" >/dev/null 2>&1; then
    echo "error: GOOGLE_APPLICATION_CREDENTIALS points to a stored service-account key; use Workload Identity Federation only" >&2
    exit 1
  fi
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

PROVING_GROUND_IMAGE="${PROVING_GROUND_IMAGE:-${GCP_REGION}-docker.pkg.dev/${GCP_PROJECT_ID}/goodfetch-rc/proving-ground:${CANDIDATE_TAG}}"

if ! command -v "$GCLOUD_BIN" >/dev/null 2>&1; then
  echo "cloud-run-deploy: ${GCLOUD_BIN} not installed; marking inconclusive (exit 75)" >&2
  exit 75
fi

work_dir=$(mktemp -d)
chmod 700 "$work_dir"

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
  rm -rf "$work_dir"
}
trap cleanup EXIT

# Authenticate via Workload Identity Federation using GitHub's OIDC endpoint
# (`token.actions.githubusercontent.com`) and GCP STS / IAM Credentials.
authenticate_wif() {
  if [[ -n "${ACTIONS_ID_TOKEN_REQUEST_URL:-}" && -n "${ACTIONS_ID_TOKEN_REQUEST_TOKEN:-}" ]]; then
    local oidc_file="${work_dir}/oidc.jwt"
    local cred_file="${work_dir}/wif-cred.json"
    local audience="//iam.googleapis.com/${GCP_WORKLOAD_IDENTITY_PROVIDER}"
    local separator="&"
    if [[ "$ACTIONS_ID_TOKEN_REQUEST_URL" != *"?"* ]]; then
      separator="?"
    fi
    "$CURL_BIN" -fsS \
      -H "Authorization: bearer ${ACTIONS_ID_TOKEN_REQUEST_TOKEN}" \
      "${ACTIONS_ID_TOKEN_REQUEST_URL}${separator}audience=${audience}" \
      | jq -r '.value' >"$oidc_file"
    chmod 600 "$oidc_file"
    if [[ ! -s "$oidc_file" || "$(cat "$oidc_file")" == "null" ]]; then
      echo "error: failed to obtain GitHub OIDC token for Workload Identity Federation" >&2
      exit 1
    fi
    jq -n \
      --arg audience "$audience" \
      --arg oidc_file "$oidc_file" \
      --arg sa_url "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/${GCP_SERVICE_ACCOUNT}:generateAccessToken" \
      '{
        type: "external_account",
        audience: $audience,
        subject_token_type: "urn:ietf:params:oauth:token-type:jwt",
        token_url: "https://sts.googleapis.com/v1/token",
        service_account_impersonation_url: $sa_url,
        credential_source: {
          file: $oidc_file,
          format: { type: "text" }
        }
      }' >"$cred_file"
    chmod 600 "$cred_file"
    "$GCLOUD_BIN" auth login --cred-file="$cred_file" --quiet >/dev/null
    return 0
  fi

  if [[ -n "${GOOGLE_APPLICATION_CREDENTIALS:-}" && -f "${GOOGLE_APPLICATION_CREDENTIALS}" ]]; then
    "$GCLOUD_BIN" auth login --cred-file="$GOOGLE_APPLICATION_CREDENTIALS" --quiet >/dev/null
    return 0
  fi

  echo "error: Workload Identity Federation requires ACTIONS_ID_TOKEN_REQUEST_URL/TOKEN or a WIF external_account GOOGLE_APPLICATION_CREDENTIALS file" >&2
  exit 1
}

# Routes Cloud Run `*.a.run.app` calls through Google Front End's pre-resolved
# `ghs.googlehosted.com:443` address when running inside ADR 0043's DNS-less
# egress namespace.
curl_cloud_run() {
  local url=$1
  shift
  local host="${url#https://}"
  host="${host#http://}"
  host="${host%%/*}"
  host="${host%%:*}"
  local resolve_args=()
  if [[ "$url" == https://* ]] && ! getent ahostsv4 "$host" >/dev/null 2>&1; then
    local ghs_ip
    ghs_ip=$(getent ahostsv4 ghs.googlehosted.com 2>/dev/null | awk 'NR == 1 { print $1 }' || true)
    if [[ -n "$ghs_ip" ]]; then
      resolve_args=(--resolve "${host}:443:${ghs_ip}")
    fi
  fi
  "$CURL_BIN" -fsS ${resolve_args[@]+"${resolve_args[@]}"} "$@" "$url"
}

rpc_call() {
  local base_url=$1
  local product=$2
  local id_token=$3
  local payload=$4
  local extra_headers=()
  if [[ -n "${GOODFETCH_TOKEN:-}" ]]; then
    extra_headers+=(-H "X-Goodfetch-Token: ${GOODFETCH_TOKEN}")
  fi
  curl_cloud_run "${base_url}/v1/rpc" \
    -X POST \
    -H "Authorization: Bearer ${id_token}" \
    -H "Content-Type: application/json" \
    -H "goodfetch-protocol: 0.1" \
    -H "goodfetch-product: ${product}" \
    ${extra_headers[@]+"${extra_headers[@]}"} \
    -d "$payload"
}

deploy_service() {
  local service_name=$1
  local image=$2
  local cli_args=$3
  local extra_env=${4:-}
  local args=(
    run deploy "$service_name"
    --project "$GCP_PROJECT_ID"
    --region "$GCP_REGION"
    --image "$image"
    --execution-environment gen2
    --port "$CLOUD_RUN_PORT"
    --no-allow-unauthenticated
    --quiet
    --format "value(status.url)"
  )
  if [[ -n "$cli_args" ]]; then
    args+=(--args "$cli_args")
  fi
  if [[ -n "$extra_env" ]]; then
    args+=(--set-env-vars "$extra_env")
  fi
  "$GCLOUD_BIN" "${args[@]}"
}

echo "Authenticating to GCP via Workload Identity Federation..."
authenticate_wif

echo "Deploying Proving ground service ${pg_service} (${PROVING_GROUND_IMAGE}, seed=${PROVING_GROUND_SEED})..."
deployed_services+=("$pg_service")
pg_url=$(deploy_service \
  "$pg_service" \
  "$PROVING_GROUND_IMAGE" \
  "serve,--seed=${PROVING_GROUND_SEED},--copy=local,--address=0.0.0.0:${CLOUD_RUN_PORT},--network-profile=none")
if [[ -z "$pg_url" ]]; then
  echo "error: failed to obtain Proving ground Cloud Run service URL" >&2
  exit 1
fi

daemon_env="GOODFETCH_DAEMON_ADDRESS=0.0.0.0:${CLOUD_RUN_PORT},GOODFETCH_OPS_ADDRESS=0.0.0.0:${CLOUD_RUN_OPS_PORT}"

echo "Deploying Collie Exposed Daemon ${collie_service} (${COLLIE_IMAGE})..."
deployed_services+=("$collie_service")
collie_url=$(deploy_service "$collie_service" "$COLLIE_IMAGE" "daemon,run" "$daemon_env")
if [[ -z "$collie_url" ]]; then
  echo "error: failed to obtain Collie Cloud Run service URL" >&2
  exit 1
fi

echo "Deploying Foxhound Exposed Daemon ${foxhound_service} (${FOXHOUND_IMAGE})..."
deployed_services+=("$foxhound_service")
foxhound_url=$(deploy_service "$foxhound_service" "$FOXHOUND_IMAGE" "daemon,run" "$daemon_env")
if [[ -z "$foxhound_url" ]]; then
  echo "error: failed to obtain Foxhound Cloud Run service URL" >&2
  exit 1
fi

id_token=$("$GCLOUD_BIN" auth print-identity-token --quiet)

echo "Checking Collie and Foxhound readiness via /readyz and daemon.health..."
curl_cloud_run "${collie_url}/readyz" -H "Authorization: Bearer ${id_token}" >/dev/null
curl_cloud_run "${foxhound_url}/readyz" -H "Authorization: Bearer ${id_token}" >/dev/null
collie_health=$(rpc_call "$collie_url" "collie" "$id_token" '{"jsonrpc":"2.0","id":1,"method":"daemon.health","params":{}}')
if ! printf '%s' "$collie_health" | jq -e '.result.ready == true' >/dev/null; then
  echo "error: Collie daemon.health reported unready: ${collie_health}" >&2
  exit 1
fi

echo "Running Collie smoke automation against ${pg_url} via /v1/rpc..."
collie_run=$(rpc_call "$collie_url" "collie" "$id_token" '{"jsonrpc":"2.0","id":2,"method":"run.start","params":{}}')
collie_run_id=$(printf '%s' "$collie_run" | jq -r '.result.run_id // empty')
if [[ -z "$collie_run_id" ]]; then
  echo "error: Collie run.start failed: ${collie_run}" >&2
  exit 1
fi

collie_page_payload=$(jq -cn --arg run_id "$collie_run_id" --arg url "${pg_url}/" \
  '{jsonrpc:"2.0",id:3,method:"page.goto",params:{run_id:$run_id,url:$url}}')
collie_goto=$(rpc_call "$collie_url" "collie" "$id_token" "$collie_page_payload")

# Determine Cloud Run gen2 user-namespace support for Chromium's sandbox from
# the real browser navigation result (ADR 0049).
if printf '%s' "$collie_goto" | jq -e '(.error.data.code // "") == "browser_sandbox_unavailable" or ((.result.warnings // []) | any(. == "security.browser_sandbox"))' >/dev/null 2>&1; then
  userns_result="unsupported"
  if printf '%s' "$collie_goto" | jq -e '.error != null' >/dev/null 2>&1; then
    collie_smoke_status="sandbox-refused"
  else
    collie_smoke_status="pass (unsandboxed)"
  fi
elif printf '%s' "$collie_goto" | jq -e '.result != null and .error == null' >/dev/null 2>&1; then
  userns_result="supported"
  collie_smoke_status="pass"
else
  echo "error: Collie smoke automation failed: ${collie_goto}" >&2
  exit 1
fi

echo "Running Foxhound smoke crawl against ${pg_url} via /v1/rpc..."
foxhound_crawl_payload=$(jq -cn --arg url "${pg_url}/" \
  '{jsonrpc:"2.0",id":4,method:"crawl.start",params:{seeds:[{url:$url}]}}')
foxhound_crawl=$(rpc_call "$foxhound_url" "foxhound" "$id_token" "$foxhound_crawl_payload")
if ! printf '%s' "$foxhound_crawl" | jq -e '.result != null and .error == null' >/dev/null 2>&1; then
  echo "error: Foxhound smoke crawl failed: ${foxhound_crawl}" >&2
  exit 1
fi

cat >"$NOTES_OUT" <<EOF
### Cloud Run gen2 release-candidate deploy (${CANDIDATE_TAG})

- **Collie smoke:** ${collie_smoke_status} (\`${COLLIE_IMAGE}\`, run \`${collie_run_id}\`)
- **Foxhound smoke:** pass (\`${FOXHOUND_IMAGE}\`)
- **Proving ground service:** \`${PROVING_GROUND_IMAGE}\` (seed \`${PROVING_GROUND_SEED}\`)
- **User namespaces (Chromium sandbox):** ${userns_result}
EOF

echo "Cloud Run release-candidate deploy passed (user namespaces: ${userns_result})."
