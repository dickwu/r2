#!/usr/bin/env bash
# Post a workflow status callback. Credentials are read only from the environment.
set -euo pipefail

if [[ -z "${R2_BOT_WEBHOOK_URL:-}" || -z "${R2_BOT_WEBHOOK_SECRET:-}" ]]; then
  exit 0
fi

# The self-hosted macOS runner may fail before it adds Homebrew to PATH.
if [[ "$(uname -s)" == "Darwin" ]]; then
  PATH="$PATH:/opt/homebrew/bin:/usr/local/bin"
  export PATH
fi

if ! command -v jq >/dev/null 2>&1 || ! command -v curl >/dev/null 2>&1; then
  echo "::warning::Bot notification skipped because curl or jq is unavailable."
  exit 1
fi

umask 077
tmp_base="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
if command -v cygpath >/dev/null 2>&1; then
  tmp_base=$(cygpath -u "$tmp_base")
fi
tmp=$(mktemp -d "$tmp_base/bot-notify.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

write_curl_config() {
  # Credentials go through protected files, never through curl's command arguments.
  jq -rn '
    def bs: [92] | implode;
    def quote: [34] | implode;
    def esc:
      split(bs) | join(bs + bs)
      | split(quote) | join(bs + quote);
    (if (env.CFG_URL // "") != "" then
       "url = " + quote + (env.CFG_URL | esc) + quote
     else empty end),
    ("header = " + quote + (("Authorization: Bearer " + env.CFG_SECRET) | esc) + quote)
  ' > "$1"
}


event="${NOTIFY_EVENT:?NOTIFY_EVENT is required}"
tag="${NOTIFY_TAG:-}"
version="${NOTIFY_VERSION:-}"

if [[ -n "$tag" ]]; then
  version=${tag#v}
elif [[ -n "$version" ]]; then
  tag="v$version"
elif [[ "${GITHUB_REF:-}" == refs/tags/* ]]; then
  tag="${GITHUB_REF#refs/tags/}"
  version=${tag#v}
elif [[ -f "${GITHUB_WORKSPACE:-.}/package.json" ]]; then
  version=$(jq -r '.version // empty' "${GITHUB_WORKSPACE:-.}/package.json" 2>/dev/null || true)
  if [[ -n "$version" ]]; then
    tag="v$version"
  fi
fi

platform="${NOTIFY_PLATFORM:-}"
case "$platform" in
  macos-*)
    case "${NOTIFY_TARGET:-}" in
      *aarch64-apple-darwin*) platform=macos-aarch64 ;;
      *x86_64-apple-darwin*) platform=macos-x86_64 ;;
    esac
    ;;
  windows-*) platform=windows-x86_64 ;;
  ubuntu-* | linux-*) platform=linux-x86_64 ;;
esac

api="${GITHUB_API_URL:-https://api.github.com}"
server="${GITHUB_SERVER_URL:-https://github.com}"
repo="${GITHUB_REPOSITORY:-}"
run_id="${GITHUB_RUN_ID:-}"
attempt="${GITHUB_RUN_ATTEMPT:-1}"
run_url="$server/$repo/actions/runs/$run_id"

printf '[]\n' > "$tmp/api-jobs.json"
api_available=false
if [[ "$event" == "release.completed" && -n "${NOTIFY_GITHUB_TOKEN:-}" ]]; then
  CFG_URL='' CFG_SECRET="$NOTIFY_GITHUB_TOKEN" write_curl_config "$tmp/github.conf"
  if curl -q --silent --show-error --fail \
    --config "$tmp/github.conf" \
    --connect-timeout 5 --max-time 10 \
    --retry 2 --retry-delay 2 --retry-max-time 30 \
    --header 'Accept: application/vnd.github+json' \
    --output "$tmp/api-response.json" \
    "$api/repos/$repo/actions/runs/$run_id/attempts/$attempt/jobs?per_page=100" \
    2>/dev/null &&
    jq -e '.jobs | arrays' "$tmp/api-response.json" > "$tmp/parsed-jobs.json" 2>/dev/null; then
    cp "$tmp/parsed-jobs.json" "$tmp/api-jobs.json"
    api_available=true
  else
    echo "::warning::Could not read individual platform results; sending aggregate release results."
  fi
fi

export N_EVENT="$event" N_TAG="$tag" N_VERSION="$version" N_PLATFORM="$platform"
export N_RUN_URL="$run_url" N_ATTEMPT="$attempt"

jq -n \
  --argjson needs "${NOTIFY_NEEDS:-null}" \
  --slurpfile api_jobs "$tmp/api-jobs.json" \
  --argjson api_available "$api_available" '
  def nullable: if . == null or . == "" then null else . end;
  def e(k): env[k] // "";
  def overall(results):
    if (results | index("failure")) != null then "failure"
    elif (results | index("cancelled")) != null then "cancelled"
    elif (results | length) > 0 and (results | all(. == "success")) then "success"
    elif (results | index("skipped")) != null then "skipped"
    else "failure"
    end;

  ($needs // {}) as $n
  | ($n | with_entries(.value = .value.result)) as $jobs
  | (if e("N_EVENT") == "release.completed"
       then overall($jobs | [.[]])
       else e("NOTIFY_STATUS")
     end) as $status
  | [
      {platform: "macos-aarch64", match: "aarch64-apple-darwin"},
      {platform: "macos-x86_64", match: "x86_64-apple-darwin"},
      {platform: "windows-x86_64", match: "windows-"},
      {platform: "linux-x86_64", match: "ubuntu-"}
    ] as $expected
  | [
      $expected[] as $p
      | (
          [$api_jobs[0][]
            | select(.name | startswith("publish-tauri ("))
            | select(.name | contains($p.match))]
          | sort_by(.id) | last
        ) as $j
      | (
          if $j != null then ($j.conclusion // $j.status)
          elif ($jobs["publish-tauri"] // "") == "skipped" then "skipped"
          elif ($jobs["publish-tauri"] // "") == "success" then "success"
          else "unknown"
          end
        ) as $ps
      | {
          platform: $p.platform,
          status: $ps,
          conclusion: $ps,
          job: ($j.name // null),
          job_id: ($j.id // null),
          job_url: ($j.html_url // null),
          failed_steps: [($j.steps // [])[] | select(.conclusion == "failure" or .conclusion == "timed_out") | .name]
        }
    ] as $platforms
  | (e("N_TAG") | nullable) as $tag
  | (
      if e("NOTIFY_SUMMARY") != "" then e("NOTIFY_SUMMARY")
      elif e("N_EVENT") == "release.completed" then
        "Release " + ($tag // "") + ": " + ($status // "") + " ("
        + ($platforms | map(.platform + ": " + (.status // "unknown")) | join(", ")) + ")"
      elif e("N_EVENT") == "release.created" then
        if $status == "success" then
          "GitHub release " + ($tag // "")
          + (if e("NOTIFY_DRAFT") == "true" then ": draft ready"
             elif e("NOTIFY_DRAFT") == "false" then ": existing published release reused"
             else ": ready" end)
        else
          "GitHub release " + ($tag // "") + " creation: " + $status
        end
      else
        (e("GITHUB_WORKFLOW")) + ($tag | if . == null then "" else " " + . end)
        + (e("N_PLATFORM") | if . == "" then "" else " " + . end)
        + ": " + $status
      end
    ) as $summary
  | {
      source: "github-actions",
      repo: e("GITHUB_REPOSITORY"),
      workflow: e("GITHUB_WORKFLOW"),
      event: e("N_EVENT"),
      version: (e("N_VERSION") | nullable),
      tag: $tag,
      platform: (e("N_PLATFORM") | nullable),
      job: (e("GITHUB_JOB") | nullable),
      status: $status,
      conclusion: $status,
      run_id: (e("GITHUB_RUN_ID") | if test("^[0-9]+$") then tonumber else nullable end),
      run_url: e("N_RUN_URL"),
      run_attempt: (e("N_ATTEMPT") | if test("^[0-9]+$") then tonumber else nullable end),
      sha: e("GITHUB_SHA"),
      summary: $summary
    }
  + (if e("NOTIFY_RELEASE_ID") != "" then {
        release_id: (e("NOTIFY_RELEASE_ID") | if test("^[0-9]+$") then tonumber else . end),
        draft: (if e("NOTIFY_DRAFT") == "true" then true elif e("NOTIFY_DRAFT") == "false" then false else null end)
      } else {} end)
  + (if e("N_EVENT") == "release.completed" then {
        jobs: $jobs,
        platforms: $platforms,
        platform_details_available: $api_available
      } else {} end)
' > "$tmp/payload.json"

CFG_URL="$R2_BOT_WEBHOOK_URL" CFG_SECRET="$R2_BOT_WEBHOOK_SECRET" write_curl_config "$tmp/curl.conf"

rc=0
http_code=$(curl -q --silent --show-error \
  --config "$tmp/curl.conf" \
  --request POST \
  --fail-with-body \
  --connect-timeout 5 \
  --max-time 10 \
  --retry 2 \
  --retry-delay 2 \
  --retry-max-time 30 \
  --header 'Content-Type: application/json' \
  --data-binary "@$tmp/payload.json" \
  --output "$tmp/response" \
  --write-out '%{http_code}' \
  2>/dev/null) || rc=$?

if [[ "$rc" -eq 0 && "$http_code" =~ ^2[0-9][0-9]$ ]]; then
  echo "Bot notification $event sent (HTTP $http_code)."
  exit 0
fi

echo "::warning::Bot notification $event failed (HTTP ${http_code:-000}, curl exit $rc). The release workflow is unaffected."
exit 1
