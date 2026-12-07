#!/bin/sh
# Time from a file being put on the server (as another client would) to it
# appearing in a local sync folder. Works with any sync client, so the same
# number can be taken for BetterSync and the official client.
#
#   scripts/bench-appear.sh LOCAL_DIR REMOTE_DIR [RUNS]
#
# LOCAL_DIR is the synced local folder and REMOTE_DIR the server folder it
# syncs, relative to the user's files (for example bench/notify). Settings as
# for the bench example: BENCH_SERVER, BENCH_USER, BENCH_PASSWORD (defaults:
# the Docker test server and its throwaway test user).
set -eu

local_dir=$1
remote_dir=$2
runs=${3:-5}
server=${BENCH_SERVER:-http://localhost:8080}
user=${BENCH_USER:-alice}
password=${BENCH_PASSWORD:-bettersync-alice-dev}

now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }

i=0
while [ "$i" -lt "$runs" ]; do
    name="appear-$(date +%s)-$i.txt"
    curl -fsS -o /dev/null -u "$user:$password" -T /etc/hosts \
        "$server/remote.php/dav/files/$user/$remote_dir/$name"
    start=$(now)
    waited=0
    until [ -f "$local_dir/$name" ]; do
        sleep 0.05
        waited=$((waited + 1))
        if [ "$waited" -gt 1200 ]; then
            echo "run $i: not there after 60 s" >&2
            exit 1
        fi
    done
    end=$(now)
    echo "run $i: $(perl -e "printf '%.2f', $end - $start") s"
    # Let the client settle before the next file.
    sleep 3
    i=$((i + 1))
done
