#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail

app=${1:-equibop}
duration=${2:-90}
mode=${3:-}
[[ $# -le 3 && -n $app && $duration =~ ^[1-9][0-9]{0,3}$ && ( -z $mode || $mode == --compare-playback ) ]] || {
  echo 'usage: bash call-dip.sh [PipeWire application name] [seconds: 1-9999] [--compare-playback]' >&2
  exit 2
}
for tool in pw-dump loudnessd jq timeout; do command -v "$tool" >/dev/null; done
filter=$(dirname -- "$0")/call-dip.jq
umask 077
log=$(mktemp --suffix=.ndjson "${TMPDIR:-/tmp}/loudnessd-call-dip.XXXXXXXX")
echo "Meter and routing metadata: $log"
deadline=$((SECONDS + duration))
samples=0
while (( SECONDS < deadline )); do
  stamp=$(date --iso-8601=ns)
  if status=$(timeout 2 loudnessd msg status-json) &&
     row=$(timeout 3 pw-dump | jq -ce --arg app "$app" --arg mode "$mode" --arg time "$stamp" --argjson status "$status" -f "$filter"); then
    printf '%s\n' "$row" >>"$log"
    samples=$((samples + 1))
  else
    jq -cn --arg time "$stamp" '{time:$time,error:"status or graph unavailable"}' >>"$log"
  fi
  sleep 0.5
done
(( samples > 0 )) || { echo "No successful snapshots" >&2; exit 1; }
jq -n 'reduce inputs as $s ({snapshots:0, playback_metered:0, capture_metered:0};
  .snapshots += 1 |
  .playback_metered += (if any($s.streams[]?; .domain=="playback" and .source_lufs!=null) then 1 else 0 end) |
  .capture_metered += (if any($s.streams[]?; .domain=="capture" and .source_lufs!=null) then 1 else 0 end))' "$log"
