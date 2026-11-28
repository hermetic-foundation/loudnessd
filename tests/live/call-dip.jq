# SPDX-License-Identifier: AGPL-3.0-or-later
def node:
  .info.props as $p |
  {id, serial:$p["object.serial"], class:$p["media.class"], name:$p["node.name"],
   application:$p["application.name"], app_id:$p["application.id"],
   volume:([.info.params.Props[]? | select(has("channelVolumes") or has("volume")) |
     {volume, channelVolumes, softVolumes, mute, softMute}] | first)};
def matches($name):
  any(.application,.app_id,.name; type=="string" and ascii_downcase==$name);
($app | ascii_downcase) as $name |
[.[] | select(.type=="PipeWire:Interface:Node") | node] as $nodes |
[$nodes[] | select(
  (.class=="Stream/Input/Audio" and matches($name)) or
  (.class=="Stream/Output/Audio" and (matches($name) or $mode=="--compare-playback")))] as $apps |
[$status.streams[] | select(.node_id as $id | any($apps[]; .id==$id))] as $streams |
([$apps[].id, ($streams[].filter_node_id | numbers)] | unique) as $ids |
[.[] | select(.type=="PipeWire:Interface:Link") | .info |
 {from:.["output-node-id"],to:.["input-node-id"],state} |
 select(. as $edge | any($ids[]; .==$edge.from or .==$edge.to))] | unique as $links |
{time:$time, daemon_pid:$status.process.pid, enabled:$status.enabled,
 streams:$streams, app_node_ids:[$apps[].id],
 nodes:[$nodes[] | .id as $id | select(any($ids[]; .==$id) or any($links[]; .from==$id or .to==$id))],
 links:$links}
