#!/usr/bin/env bash
# Remove containers, volumes and networks left behind by the spike's act runs.
# Only touches containers whose workspace mount points into $SPIKE_SCRATCH
# (act mounts the workspace volume at the host path of the repo), so other
# act users on this machine are left alone.
set -u
SCRATCH="${SPIKE_SCRATCH:-${TMPDIR:-/tmp}/git-land-spike}"
needle="${SCRATCH#/private}"
for c in $(docker ps -a --format '{{.Names}}' | grep '^act-'); do
  if docker inspect "$c" --format '{{range .Mounts}}{{.Destination}} {{end}}' 2>/dev/null | grep -q "$needle"; then
    nets=$(docker inspect "$c" --format '{{range $k,$v := .NetworkSettings.Networks}}{{$k}} {{end}}')
    docker rm -f -v "$c" >/dev/null && echo "removed container $c"
    base="${c%%-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]-*}"
    docker volume rm "$c" "$c-env" >/dev/null 2>&1
    for n in $nets; do case "$n" in act-*) docker network rm "$n" >/dev/null 2>&1 && echo "removed network $n";; esac; done
  fi
done
exit 0
