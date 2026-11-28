#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail
case ${0##*/} in
  pw-dump)
    jq -n 'def node($id;$name;$class): {id:$id,type:"PipeWire:Interface:Node", info:{
      props:{"node.name":$name,"media.class":$class},params:{Props:[{channelVolumes:[1]}]}}};
      def link($a;$b): {type:"PipeWire:Interface:Link",info:{"output-node-id":$a,"input-node-id":$b,state:"active"}};
      [node(1;"Equibop";"Stream/Output/Audio"),node(2;"equibop";"Stream/Input/Audio"),
       node(3;"different";"Stream/Output/Audio"),node(4;"game";"Stream/Output/Audio"),
       node(5;"other mic";"Stream/Input/Audio"),node(10;"filter";null),node(12;"mic";"Audio/Source"),
       link(1;10),link(12;2),link(3;20),link(4;20),link(12;5)]'
    exit ;;
  loudnessd)
    [[ "$*" == "msg status-json" ]]
    printf '%s\n' '{"process":{"pid":42},"streams":[{"application":"electron","domain":"playback","node_id":1,"filter_node_id":10,"source_lufs":-17},{"application":"electron","domain":"capture","node_id":2,"source_lufs":-22},{"application":"electron","node_id":3}]}'
    exit ;;
esac
here=$(dirname "$(realpath "$0")")
tmp=$(mktemp -d)
trap 'rm -r -- "$tmp"' EXIT
install -m755 "$0" "$tmp/pw-dump"
ln -s pw-dump "$tmp/loudnessd"
out=$(PATH="$tmp:$PATH" TMPDIR="$tmp" bash "$here/call-dip.sh" equibop 2)
log=$(find "$tmp" -name '*.ndjson' -print -quit)
jq -se 'length>0 and all(.[];
  [.streams[].node_id]==[1,2] and [.nodes[].id]==[1,2,10,12] and
  (.links|length)==2 and .daemon_pid==42)' "$log" >/dev/null
tail -n +2 <<<"$out" | jq -e '.snapshots>0 and .capture_metered==.snapshots and .playback_metered==.snapshots' >/dev/null
[[ $(stat -c %a "$log") == 600 ]]
jq -nr -f "$here/call-dip-timeline.jq" "$log" |
  awk -F '\t' '$2=="playback" && $5==-17 {p++} $2=="capture" && $5==-22 {c++} END {exit !(p && c)}'
echo 'PASS: duplex streams, other Electron app excluded, routing, private log, metered summary'
out=$(PATH="$tmp:$PATH" TMPDIR="$tmp" bash "$here/call-dip.sh" equibop 2 --compare-playback)
log=${out%%$'\n'*}
log=${log#Meter and routing metadata: }
jq -se 'length>0 and all(.[];
  .app_node_ids==[1,2,3,4] and [.streams[].node_id]==[1,2,3] and
  any(.links[]; .from==4 and .to==20))' "$log" >/dev/null
jq -nr -f "$here/call-dip-timeline.jq" "$log" |
  awk -F '\t' '$2=="playback" && $12=="not in daemon status" && $13=="game" {found=1} END {exit !found}'
echo 'PASS: comparison includes unmanaged playback and excludes unrelated capture'
