#!/bin/sh
# OpenCore Energy Flow — entrypoint.
#
# Draait als root (de default van de HA-supervisor voor add-ons): /data wordt
# per installatie root-eigenaar gemount en ownership-variatie mag geen
# startup-fout geven; root schrijft ongeacht eigenaar. De chown blijft staan
# als voorbereiding op een eventuele privilege-drop in de toekomst. De
# schrijftest geeft een duidelijke logregel als /data onbeschrrijfbaar is.
set -eu

DATA_DIR="${HEMS_DATA_DIR:-/data}"
echo "opencore-entrypoint: build 0.1.2, uid=$(id -u), data=$DATA_DIR"

mkdir -p "$DATA_DIR/exports" "$DATA_DIR/logs"
chown -R hems:hems "$DATA_DIR" 2>/dev/null || true

if touch "$DATA_DIR/.writetest" 2>/dev/null; then
    rm -f "$DATA_DIR/.writetest"
    echo "opencore-entrypoint: $DATA_DIR is writable"
else
    echo "opencore-entrypoint: WARNING: $DATA_DIR is NOT writable"
fi

exec "$@"