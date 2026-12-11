#!/bin/sh
# Container entrypoint.
#
# Started as root (the default), it:
#   1. gives the `puffin` user the uid/gid from PUID/PGID (default 1000:1000),
#   2. hands the data directory to `puffin`,
# and then runs the app as `puffin`.
#
# Started with an explicit non-root user (`--user`, `user:` in compose), it runs
# the binary directly and leaves everything alone.
set -e

app=/usr/local/bin/punctual-puffin

if [ "$(id -u)" != "0" ]; then
    exec "$app" "$@"
fi

uid="${PUID:-1000}"
gid="${PGID:-1000}"
case "$uid$gid" in
    *[!0-9]*) echo "PUID and PGID must be numeric (got PUID=$uid PGID=$gid)" >&2; exit 1 ;;
esac

if [ "$uid" != "$(id -u puffin)" ] || [ "$gid" != "$(id -g puffin)" ]; then
    sed -i "s/^puffin:x:[0-9]*:[0-9]*:/puffin:x:$uid:$gid:/" /etc/passwd
    sed -i "s/^puffin:x:[0-9]*:/puffin:x:$gid:/" /etc/group
fi

data_dir="${PUFFIN_DATA_DIR:-/data}"
mkdir -p "$data_dir"
chown -R puffin:puffin "$data_dir" 2>/dev/null \
    || echo "warning: could not chown $data_dir; make it writable for uid $uid" >&2

exec su-exec puffin "$app" "$@"
