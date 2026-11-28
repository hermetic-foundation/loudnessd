# SPDX-License-Identifier: AGPL-3.0-or-later
# Run with jq -nr -f call-dip-timeline.jq LOG.
(["time","domain","node/serial","meter_seq","source_LUFS","P90_LUFS",
  "gain_dB","limiter_dB","output_LUFS","user_volume","user_mute","route","application"] | @tsv),
(inputs as $row |
 ([$row.app_node_ids[]?] + [$row.streams[]?.node_id] | unique) as $ids |
 if ($row.error or ($ids | length)==0) then
   [$row.time,($row.error // "no matching stream")]
 else
   $ids[] as $id |
   ([$row.nodes[] | select(.id==$id)] | first) as $node |
   ([$row.streams[] | select(.node_id==$id)] | first) as $s |
   [$row.time,($s.domain // (if $node.class=="Stream/Output/Audio" then "playback" else "capture" end)),
    "\($id)/\($node.serial // "?")",$s.meter_sequence,
    $s.source_lufs,$s.reference_lufs,$s.gain_db,$s.limiter_db,$s.output_lufs,
    $s.user_volume,$s.user_muted,($s.route // "not in daemon status"),($node.application // $node.name)]
 end | @tsv)
