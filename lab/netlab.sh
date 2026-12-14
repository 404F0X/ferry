#!/bin/sh
# usage: netlab.sh up [tunem args...] | down
# A = 10.77.0.1 (namespace f4a, sender), B = 10.77.0.2 (namespace f4b, receiver)
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
case "$1" in
up)
  shift
  "$0" down >/dev/null 2>&1 || true
  ip netns add f4a; ip netns add f4b
  "$HERE/tunem" "$@" > /tmp/tunem.out 2>/tmp/tunem.err &
  echo $! > /tmp/tunem.pid
  for i in $(seq 50); do grep -q ready /tmp/tunem.out 2>/dev/null && break; sleep 0.05; done
  for pair in "f4a ta 10.77.0.1" "f4b tb 10.77.0.2"; do
    set -- $pair
    ip netns exec $1 ip link set lo up
    ip netns exec $1 ip addr add $3/24 dev $2
    ip netns exec $1 ip link set $2 up mtu 1500 txqueuelen 1000
  done
  ;;
down)
  [ -f /tmp/tunem.pid ] && kill "$(cat /tmp/tunem.pid)" 2>/dev/null || true
  rm -f /tmp/tunem.pid; sleep 0.1
  ip netns del f4a 2>/dev/null || true; ip netns del f4b 2>/dev/null || true
  ;;
outage) kill -USR1 "$(cat /tmp/tunem.pid)" ;;
restore) kill -USR2 "$(cat /tmp/tunem.pid)" ;;
esac
