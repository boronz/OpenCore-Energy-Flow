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
# Buildmarker komt uit de image (HEMS_BUILD_VERSION, gezet via build-arg
# APP_VERSION in de Dockerfile/workflow) — een hardcoded string werd
# vergeten mee te verhogen en maakte de log misleidend.
echo "opencore-entrypoint: build ${HEMS_BUILD_VERSION:-onbekend}, uid=$(id -u), data=$DATA_DIR"

mkdir -p "$DATA_DIR/exports" "$DATA_DIR/logs"
chown -R hems:hems "$DATA_DIR" 2>/dev/null || true

if touch "$DATA_DIR/.writetest" 2>/dev/null; then
    rm -f "$DATA_DIR/.writetest"
    echo "opencore-entrypoint: $DATA_DIR is writable"
else
    echo "opencore-entrypoint: WARNING: $DATA_DIR is NOT writable"
fi

exec "$@"