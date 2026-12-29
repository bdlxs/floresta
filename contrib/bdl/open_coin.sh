#!/bin/bash
# open_coin.sh COIN [MODE...]: starts the pools of a synced coin and adds them to the door.
# Solo, PPLNS and PROP each have a service; miners reach all of them through the same public port.
set -eu
umask 077
COIN=$1; shift; MODES=${*:-SOLO PPLNS PROP}
HOME_=$HOME/.config; CONF=$HOME_/bdl-multipool; UNITS=$HOME_/systemd/user; LIB=$HOME/.local/lib/bdl-shared-pool
PUBLIC=mine.bdl-pool.com:22045
case $COIN in
  BTC) RPC=38332 BASE=3400 HTTP="39751 3353 3354" COOKIE=%t/bdl-floresta-coins/cookie AFTER=bdl-floresta-coins ;;
  PPC) RPC=39902 BASE=3410 HTTP="3371 3355 3356" ;;
  # On our light node, see light/
  DGB) RPC=3386 BASE=3420 HTTP="3372 3357 3358" COOKIE=%h/.local/state/bdl-light-dgb/.cookie AFTER=bdl-light-dgb ;;
  BCH) RPC=3384 BASE=3430 HTTP="3373 3359 3360" COOKIE=%h/.local/state/bdl-light-bch/.cookie AFTER=bdl-light-bch ;;
  XEC) RPC=3385 BASE=3440 HTTP="3374 3361 3362" COOKIE=%h/.local/state/bdl-light-xec/.cookie AFTER=bdl-light-xec ;;
  LCC) RPC=39903 BASE=3450 HTTP="3375 3363 3364" ;;
  BXL) RPC=39736 BASE=3340 HTTP="0 3351 3352" COOKIE= AFTER=bdlxs ;;
  *) echo "Unknown coin $COIN"; exit 1 ;;
esac
low=${COIN,,}
COOKIE=${COOKIE-%h/.local/share/bdl-multipool/$low/.cookie}
AFTER=${AFTER-bdl-$low}
grep -q "^${COIN}_FEE_ADDRESS=." "$CONF/fees.env" || { echo "No fee address for $COIN"; exit 1; }
for mode in $MODES; do
  case $mode in SOLO) i=0 ;; PPLNS) i=1 ;; PROP) i=2 ;; *) echo "Unknown mode $mode"; exit 1 ;; esac
  # Solo on Bitcoin (with Namecoin) and on BDLXS have their own services
  if [ $i = 0 ] && [[ $COIN = BTC || $COIN = BXL ]]; then continue; fi
  set -- $HTTP; http=${@:$((i+1)):1}; port=$((BASE+i)); unit=bdl-$low-${mode,,}
  cat > "$UNITS/$unit.service" <<U
[Unit]
Description=BDL $COIN $mode pool (loopback)
After=$AFTER.service
StartLimitIntervalSec=0
[Service]
EnvironmentFile=%h/.config/bdl-multipool/fees.env
ExecStart=/usr/bin/python3 -EBu $LIB/solo_pool.py --door --coin $COIN --scheme $mode --rpc $RPC ${COOKIE:+--cookie $COOKIE }--fee-address \${${COIN}_FEE_ADDRESS} --folder %h/.local/state/$unit --port $port --http $http --public $PUBLIC
Restart=always
RestartSec=10
MemoryMax=400M
TasksMax=100
NoNewPrivileges=yes
UMask=0077
[Install]
WantedBy=default.target
U
  systemctl --user daemon-reload
  systemctl --user enable -q "$unit"; systemctl --user restart "$unit"
  # Only announced once it really gives work
  for try in $(seq 30); do
    if curl -sf -m 3 "http://127.0.0.1:$http/api/v1/miningboard/$COIN" | grep -q "\"payout_scheme\": \"$mode\""; then break; fi
    [ "$try" = 30 ] && { echo "$COIN $mode does not answer"; exit 1; }
    sleep 2
  done
  python3 -I - "$CONF/routes.json" "$COIN" "$mode" "$port" <<'P'
import json, os, sys
file, coin, mode, port = sys.argv[1:]
table = json.load(open(file))
table["routes"].setdefault(coin, {})[mode] = int(port)
with open(file + ".tmp", "w") as out:
    json.dump(table, out, indent=1)
os.replace(file + ".tmp", file)
P
  code=$COIN; [ $mode = SOLO ] || code=${COIN}_$mode
  grep -q "^BDL_${code}_STRATUM=" "$CONF/servers.env" || echo "BDL_${code}_STRATUM=$PUBLIC" >> "$CONF/servers.env"
  echo "$COIN $mode open"
done
systemctl --user restart bdlxs-web
