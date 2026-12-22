#!/bin/bash
# Follow the Release run of a tag until it ends or needs attention:
#   follow-release.sh v<version>
#
# Exit 0: every job succeeded          1: a job, or the run as a whole, did not succeed
#      2: a job is taking far too long, or none has been running for 25 minutes
#      3: the tag has no run, or GitHub has not answered for over an hour
#
# Why not `gh run watch`: while the macOS jobs run on this Mac, gh cannot read its token, because
# they replace the keychain search list. gh then sends its requests without one, and GitHub allows
# only 60 of those an hour for everything on this connection. `gh run watch` needs several for each
# look; this needs one and looks less often. And `gh run watch` says nothing when a job hangs.
set -u
tag=${1:-}
[ -n "$tag" ] || { echo "usage: follow-release.sh v<version>" >&2; exit 64; }
repo=dickwu/r2
run="" seen="" complaint="" looks=0 failures=0
silent=0 idle=0 # since when, 0: not at the moment

say() { echo "$(date +%H:%M:%S) $*"; }

# Puts GitHub's answer in $json. The pause before the next look depends on having a token.
ask() {
  if gh auth token >/dev/null 2>&1; then
    pause=45
    json=$(gh api "repos/$repo/actions/$1" 2>&1)
  else
    pause=150
    json=$(curl -sS --max-time 20 "https://api.github.com/repos/$repo/actions/$1" 2>&1)
  fi
}

# A used-up quota is refilled within the hour, so only give up after that.
no_answer() {
  [ "$json" = "$complaint" ] || say "no usable answer from GitHub: ${json:0:160}"
  complaint=$json
  idle=0
  [ "$silent" = 0 ] && silent=$(date +%s)
  [ $(($(date +%s) - silent)) -ge 4000 ] && { say "giving up"; exit 3; }
  sleep "$pause"
}

# The run exists a few seconds after the tag is pushed.
while [ -z "$run" ]; do
  ask "workflows/release.yml/runs?branch=$tag&per_page=1"
  run=$(jq -r '.workflow_runs | arrays | .[0].id // "none"' <<<"$json" 2>/dev/null)
  if [ -z "$run" ]; then
    no_answer
  elif [ "$run" = none ]; then
    looks=$((looks + 1))
    [ "$looks" -ge 4 ] && { say "there is no Release run for $tag"; exit 3; }
    run=""
    sleep "$pause"
  fi
done
say "run $run: https://github.com/$repo/actions/runs/$run"

while :; do
  ask "runs/$run/jobs?per_page=30"
  # One line per job: name, status, conclusion, minutes it has been running
  jobs=$(jq -r '.jobs | arrays
    | if . == [] then [{name: "none listed", status: "completed"}] else . end | .[] | [
      (.name | gsub("publish-tauri \\(|, self-hosted.*|\\)$"; "")), .status, (.conclusion // "-"),
      (if .status == "in_progress" and .started_at
       then (now - (.started_at | fromdate)) / 60 | floor else 0 end)
    ] | @tsv' <<<"$json" 2>/dev/null)
  if [ -z "$jobs" ]; then
    no_answer
    continue
  fi
  silent=0 complaint=""

  states=$(cut -f1-3 <<<"$jobs")
  if [ "$states" != "$seen" ]; then
    say "jobs:"
    sed 's/^/  /' <<<"$states"
    seen=$states
  fi

  # Just after a rerun GitHub can still list the previous attempt, so look twice.
  if cut -f3 <<<"$jobs" | grep -qvE '^(-|success|skipped)$'; then
    failures=$((failures + 1))
    [ "$failures" -ge 2 ] && { say "a job did not succeed"; exit 1; }
    sleep "$pause"
    continue
  fi
  failures=0

  # Slowest so far: macOS 25 minutes, Ubuntu 30, Windows 36.
  while IFS=$'\t' read -r name _ _ minutes; do
    limit=45
    [[ $name == windows* ]] && limit=60
    [ "$minutes" -ge "$limit" ] && { say "$name has been running for $minutes minutes"; exit 2; }
  done <<<"$jobs"

  if ! cut -f2 <<<"$jobs" | grep -qv completed; then
    # The build jobs are listed only after create-release, so ask whether the run itself is over.
    ask "runs/$run"
    case $(jq -r '.status + " " + (.conclusion // "-")' <<<"$json" 2>/dev/null) in
      "completed success") say "every job succeeded"; exit 0 ;;
      completed*) say "the run ended without success"; exit 1 ;;
    esac
  fi
  if cut -f2 <<<"$jobs" | grep -q in_progress; then
    idle=0
  else
    [ "$idle" = 0 ] && idle=$(date +%s)
    [ $(($(date +%s) - idle)) -ge 1500 ] && { say "no job has been running for 25 minutes"; exit 2; }
  fi
  sleep "$pause"
done
