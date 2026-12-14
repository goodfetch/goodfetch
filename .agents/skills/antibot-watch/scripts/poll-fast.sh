#!/usr/bin/env bash
# Fast zero-auth poll of top anti-bot & web-access feeds vs Goodfetch local pins.
# Used by .agents/skills/antibot-watch/SKILL.md.
set -euo pipefail

ROOT="${GOODFETCH_REPO:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
WIKI_DIR="${GOODFETCH_ANTIBOT_WIKI:-$ROOT/../research-private/anti-bot-and-web-access/wiki}"

UA="Goodfetch-Watch/1.0 contact@goodfetch.dev"

echo "=== 1. GOODFETCH LOCAL PINS & BASELINES ($(date -u +%Y-%m-%dT%H:%M:%SZ)) ==="
echo "Wiki dir: $WIKI_DIR"
echo "Goodfetch repo: $ROOT"
if [[ ! -d "$WIKI_DIR" ]]; then
  echo "NOTE: wiki dir not found (clone private goodfetch/research or set GOODFETCH_ANTIBOT_WIKI)"
fi
if [[ -f "$WIKI_DIR/README.md" ]]; then
  grep -m1 'Snapshot date:' "$WIKI_DIR/README.md" || true
fi
if [[ -f "$WIKI_DIR/CHANGELOG.md" ]]; then
  printf 'Latest watch entry: %s\n' "$(grep -m1 '^### \[' "$WIKI_DIR/CHANGELOG.md" | sed 's/^### //' || true)"
  echo "Per-domain freshness (ID | Last Deep | Last Watch | Next Trigger):"
  awk -F'|' '/^\| \*\*(0[1-9]|SRC)\*\*/ {
    gsub(/^[ \t]+|[ \t]+$/, "", $2);
    gsub(/^[ \t]+|[ \t]+$/, "", $4);
    gsub(/^[ \t]+|[ \t]+$/, "", $5);
    gsub(/^[ \t]+|[ \t]+$/, "", $8);
    printf "  %-6s deep=%-12s watch=%-20s next=%s\n", $2, $4, $5, $8
  }' "$WIKI_DIR/CHANGELOG.md"
fi
if [[ -f "$ROOT/crates/goodfetch-collie/src/pins.json" ]]; then
  printf 'collie chrome_for_testing: %s\n' "$(jq -r '.chrome_for_testing.build' "$ROOT/crates/goodfetch-collie/src/pins.json")"
fi
if [[ -f "$ROOT/crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json" ]]; then
  printf 'foxhound lightpanda: %s\n' "$(jq -r '.lightpanda.build' "$ROOT/crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json")"
fi
if [[ -f "$ROOT/Cargo.toml" ]]; then
  echo "Cargo.toml key deps:"
  grep -E '^(btls|wreq|wreq-util|adblock|rustls|web-bot-auth)\s*=' "$ROOT/Cargo.toml" || true
fi
if [[ -f "$ROOT/wording.toml" ]]; then
  printf 'wording.toml [[term]] entries: %s\n' "$(grep -c '^\[\[term\]\]' "$ROOT/wording.toml" || true)"
fi
if [[ -f "$ROOT/proving-ground/deploy/deploy.sh" ]]; then
  echo "proving-ground deploy.sh pins:"
  grep -E '(ANUBIS|CLOUDFLARED|ALTCHA|CAP)_VERSION=' "$ROOT/proving-ground/deploy/deploy.sh" || true
fi

echo
echo "=== 2. LIVE UPSTREAM FEEDS (PARALLEL ZERO-AUTH POLL) ==="
TMPDIR_POLL="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_POLL"' EXIT

fetch() {
  curl -fsSL --max-time 10 -A "$UA" "$1" 2>/dev/null
}

poll_jq() {
  local key="$1" label="$2" url="$3" filter="$4"
  (
    local body out
    if body="$(fetch "$url")" && out="$(printf '%s' "$body" | jq -r "$filter" 2>/dev/null)" && [[ -n "$out" ]]; then
      printf '%s\t%s\n' "$label" "$out"
    else
      printf '%s\tERR/TIMEOUT\n' "$label"
    fi
  ) >"$TMPDIR_POLL/$key.out" &
}

poll_atom_title() {
  local key="$1" label="$2" url="$3"
  (
    local body out
    if body="$(fetch "$url")" && out="$(printf '%s' "$body" | grep -oE '<title[^>]*>[^<]+' | sed -n '2p' | sed "s/^<title[^>]*>//; s/&#39;/'/g; s/&amp;/\&/g")" && [[ -n "$out" ]]; then
      printf '%s\t%s\n' "$label" "$out"
    else
      printf '%s\tERR/TIMEOUT\n' "$label"
    fi
  ) >"$TMPDIR_POLL/$key.out" &
}

poll_xml_tag() {
  local key="$1" label="$2" url="$3" tag="$4"
  (
    local body out
    if body="$(fetch "$url")" && out="$(printf '%s' "$body" | grep -oE "<${tag}[^>]*>[^<]+" | head -n1 | sed "s/^<${tag}[^>]*>//")" && [[ -n "$out" ]]; then
      printf '%s\t%s\n' "$label" "$out"
    else
      printf '%s\tERR/TIMEOUT\n' "$label"
    fi
  ) >"$TMPDIR_POLL/$key.out" &
}

poll_jq 01_cft "chrome-for-testing" \
  "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json" \
  '.channels.Stable.version + "\t" + .timestamp'
poll_jq 02_cdash_linux "chrome-stable-linux" \
  "https://chromiumdash.appspot.com/fetch_releases?channel=Stable&platform=Linux&num=1" \
  '.[0].version + "\t" + (.[0].time/1000|todate)'
poll_jq 03_cdash_win "chrome-stable-win" \
  "https://chromiumdash.appspot.com/fetch_releases?channel=Stable&platform=Windows&num=1" \
  '.[0].version + "\t" + (.[0].time/1000|todate)'
poll_jq 04_firefox "firefox-stable" \
  "https://product-details.mozilla.org/1.0/firefox_versions.json" \
  '.LATEST_FIREFOX_VERSION + "\tesr=" + .FIREFOX_ESR'
poll_jq 05_safari_tp "safari-tp" \
  "https://developer.apple.com/tutorials/data/documentation/safari-technology-preview-release-notes.json" \
  '.topicSections[0].identifiers[0] | split("/") | last'
poll_xml_tag 06_v8_insp "v8-inspector-commit" \
  "https://github.com/v8/v8/commits/main/src/inspector.atom" "updated"
poll_atom_title 07_boringssl "boringssl" "https://github.com/google/boringssl/releases.atom"
poll_atom_title 08_wreq "wreq" "https://github.com/0x676e67/wreq/releases.atom"
poll_atom_title 09_wreq_util "wreq-util" "https://github.com/0x676e67/wreq-util/releases.atom"
poll_atom_title 10_btls "btls" "https://github.com/0x676e67/btls/releases.atom"
poll_atom_title 11_impit "impit" "https://github.com/apify/impit/releases.atom"
poll_atom_title 12_primp "primp" "https://github.com/deedy5/primp/releases.atom"
poll_atom_title 13_camoufox "camoufox" "https://github.com/daijro/camoufox/releases.atom"
poll_atom_title 14_lightpanda "lightpanda" "https://github.com/lightpanda-io/browser/releases.atom"
poll_atom_title 15_anubis "anubis" "https://github.com/TecharoHQ/anubis/releases.atom"
poll_atom_title 16_altcha "altcha" "https://github.com/altcha-org/altcha/releases.atom"
poll_atom_title 17_cap "cap" "https://github.com/tiagozip/cap/releases.atom"
poll_atom_title 18_adblock "adblock-rust" "https://github.com/brave/adblock-rust/tags.atom"
poll_atom_title 19_rustls "rustls" "https://github.com/rustls/rustls/releases.atom"
poll_jq 20_wba "web-bot-auth" \
  "https://crates.io/api/v1/crates/web-bot-auth" \
  '.crate.max_version + "\t" + .crate.updated_at'
poll_xml_tag 21_ietf_wba "ietf-webbotauth" \
  "https://datatracker.ietf.org/group/webbotauth/documents/feed/" "updated"
poll_xml_tag 22_ietf_aipref "ietf-aipref" \
  "https://datatracker.ietf.org/group/aipref/documents/feed/" "updated"
poll_xml_tag 23_dmca "github-dmca" \
  "https://github.com/github/dmca/commits/master.atom" "updated"
poll_jq 24_edgar_alarum "edgar-alarum" \
  "https://data.sec.gov/submissions/CIK0001725332.json" \
  '.filings.recent.form[0] + "\t" + .filings.recent.filingDate[0]'
poll_xml_tag 25_edpb "edpb-publications" \
  "https://www.edpb.europa.eu/feed/publications_en" "pubDate"
poll_xml_tag 26_bgh "bgh-decisions" \
  "https://www.bundesgerichtshof.de/DE/Service/RSSFeed/Function/RSS_EN.xml" "pubDate"

wait
for f in "$TMPDIR_POLL"/*.out; do
  cat "$f"
done
