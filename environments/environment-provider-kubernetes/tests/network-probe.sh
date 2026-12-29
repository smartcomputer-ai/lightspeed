#!/bin/bash
# The entrypoint of the guest image for network_live.rs. For the first 15
# seconds of the machine, it tries each of NETWORK_SERVERS ("10.1.0.1:8080
# 10.1.0.2:8080") and records the outcome. The daemon starts next to it.
start=${EPOCHREALTIME/./}
probe() {
  while :; do
    ms=$(((${EPOCHREALTIME/./} - start) / 1000))
    ((ms < 15000)) || break
    outcome=closed
    timeout 0.5 bash -c "exec 3<>/dev/tcp/${1/://}" 2>/dev/null && outcome=open
    echo "$ms $1 $outcome" >>/workspace/first-connections
    sleep 0.05
  done
}
for server in $NETWORK_SERVERS; do probe "$server" & done
exec /usr/local/bin/lightspeed-envd
