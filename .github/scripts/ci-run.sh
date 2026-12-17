#!/usr/bin/env bash
set -euo pipefail

sudo prlimit --pid $$ --nofile=1048576:1048576
sudo sysctl -q fs.inotify.max_user_instances=1280
sudo sysctl -q fs.inotify.max_user_watches=655360
exec "$@"
