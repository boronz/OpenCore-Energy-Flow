#!/bin/sh
# OpenCore Energy Flow — entrypoint.
#
# Draai als root, zorg dat de data-map van de applicatiegebruiker is en
# drop daarop privileges naar uid/gid 1000 (gebruiker `hems`).
#
# Achtergrond: de Home Assistant-supervisor hangt een root-eigenaar volume
# op /data. Zonder deze stap kan de applicatie (uid 1000) daar niet in
# schrijven en crasht de app met "Permission denied (os error 13)".
set -eu

DATA_DIR="${HEMS_DATA_DIR:-/data}"
mkdir -p "$DATA_DIR/exports" "$DATA_DIR/logs"

if [ "$(id -u)" = "0" ]; then
    chown -R hems:hems "$DATA_DIR" 2>/dev/null || true
    exec setpriv --reuid=1000 --regid=1000 --clear-groups "$@"
fi

exec "$@"