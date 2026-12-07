#!/bin/sh
# Runs once, as www-data, right after Nextcloud is installed (nextcloud image
# hook). Configures the server for tests and seeds users and files.
set -eu

cd /var/www/html
occ() { php occ "$@"; }

echo "[bettersync] configuring server"
occ config:system:set skeletondirectory --value=''      # no sample files for new users
occ config:system:set templatedirectory --value=''
occ config:system:set loglevel --value=2 --type=integer
occ config:system:set auth.bruteforce.protection.enabled --value=false --type=boolean
occ config:system:set ratelimit.protection.enabled --value=false --type=boolean
# notify_push connects from another container on the compose network.
occ config:system:set trusted_proxies 0 --value='172.16.0.0/12'
occ config:system:set trusted_proxies 1 --value='192.168.0.0/16'
occ config:system:set trusted_proxies 2 --value='10.0.0.0/8'
occ app:disable password_policy || true                  # allow simple test passwords
# File locks in Redis, as recommended for production, instead of the database.
occ config:system:set memcache.locking --value='\OC\Memcache\Redis'
occ background:cron

echo "[bettersync] installing notify_push"
occ app:install notify_push || occ app:enable notify_push
# Point clients at the push server directly. `notify_push:setup` would also run
# a reverse-proxy self-test, which this setup deliberately does without.
occ config:app:set notify_push base_endpoint --value="${NOTIFY_PUSH_PUBLIC_URL:-http://localhost:7867}"

echo "[bettersync] creating users"
for entry in alice:Alice bob:Bob; do
    user="${entry%%:*}"
    OC_PASS="bettersync-$user-dev" occ user:add --password-from-env --display-name="${entry#*:}" "$user"
    # Nextcloud 33 answers 500 when a user's very first login arrives as
    # several parallel requests (they race to insert login/firstLogin). The
    # tests log in in parallel, so record a first login up front.
    now=$(date +%s)
    occ user:setting "$user" login firstLogin "$now"
    occ user:setting "$user" login lastLogin "$now"
done

echo "[bettersync] seeding files for alice"
# Works on every maintained server (`occ files:mkdir` only exists in newer
# ones). A user who never logged in has no home folder, and files:put can't
# create one. So create the folders on disk (we run as www-data, so
# ownership is right), let files:scan set up the home and register them, and
# then write the files through Nextcloud.
home=/alice/files
put_text() { printf '%b' "$2" | occ files:put - "$home/$1"; }
put_random() {
    tmp=$(mktemp)
    head -c "$2" /dev/urandom > "$tmp"
    occ files:put "$tmp" "$home/$1"
    rm -f "$tmp"
}
datadir=$(occ config:system:get datadirectory)
for dir in Documents Photos Nested/a/b/c Unicode "Spaces and (parens)" "Empty folder"; do
    mkdir -p "$datadir$home/$dir"
done
occ files:scan alice --quiet
put_text "Documents/readme.txt" 'Hello from the BetterSync test server.\n'
put_text "Documents/notes.md" '# Notes\n\n- one\n- two\n'
put_random "Photos/random-1MiB.bin" 1048576
put_random "Photos/odd-size.bin" 12345
put_text "Nested/a/b/c/deep.txt" 'deep\n'
put_text "Unicode/Žluťoučký kůň.txt" 'NFC name\n'
put_text "Unicode/📁 emoji.txt" 'emoji\n'
put_text "Spaces and (parens)/file name (1).txt" 'spaces\n'
occ files:scan alice

touch /var/www/html/data/.bettersync-seeded
echo "[bettersync] done"
