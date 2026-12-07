#!/bin/sh
set -eu

# Create the database on first start, then hand over to the daemon.
if [ ! -f "$1" ]; then
    ursadb_new "$1"
fi
exec ursadb "$@"
