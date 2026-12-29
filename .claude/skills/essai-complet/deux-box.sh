#!/bin/bash
# Deux postes sur un Internet simulé, chacun derrière sa box. À lancer en root, après `cargo build --profile fast --workspace --bins --examples`.
#   deux-box.sh code|id BOX_HOTE BOX_INVITE [secondes avant de saisir le code retour]
# Box : simple (jette en silence tout paquet inconnu), repond (y répond), dmz (le confie à un appareil), plage (n'a qu'une partie des
# ports), 4g (change de port à chaque correspondant), double (un second routeur derrière la box).
# LOIN : machines entre les deux box (8). BIN : dossier des programmes. DISPLAY : écran à partager.
# Plusieurs à la fois : NOM différent pour chacun, quatre au plus. Rien ne reste après l'essai, sauf les journaux, dont il donne le dossier.
MODE=$1; HOTE=$2; INVITE=$3; T=${NOM:-b}; BIN=${BIN:-${CARGO_TARGET_DIR:-target}/fast}; O=$(mktemp -d); I=${T}I
NS="$I ${T}A ${T}B ${T}R ${T}a ${T}b"; PIDS=""
fin() {
  exec 9>&-; kill $PIDS 2>/dev/null; sleep .3
  for n in $NS; do ip netns pids $n 2>/dev/null | xargs -r kill 2>/dev/null; ip netns del $n 2>/dev/null; done
  for p in a b; do rm -f /etc/netns/$T$p/hosts; rmdir /etc/netns/$T$p 2>/dev/null; done
}
trap fin EXIT
dans() { ip netns exec "$@"; }
for n in $NS; do ip netns add $n || exit 1; ip -n $n link set lo up; dans $n sysctl -qw net.ipv4.ip_forward=1; done
ip -n $I addr add 198.18.0.10/32 dev lo; ip -n $I addr add 198.18.0.11/32 dev lo
dans $I iptables -t mangle -A PREROUTING -j TTL --ttl-dec ${LOIN:-8}
# Câble de 10 ms : sans délai, les paquets des deux postes ne se croisent jamais comme sur Internet.
cat > $O/cable.py <<'P'
import ctypes, fcntl, heapq, os, select, struct, sys, time
libc = ctypes.CDLL(None)
def tap(ns, name):
    libc.setns(os.open(f"/var/run/netns/{ns}", os.O_RDONLY), 0x40000000)
    t = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK)
    fcntl.ioctl(t, 0x400454CA, struct.pack("16sH14x", name.encode(), 0x1002))
    return t
a, b = tap(*sys.argv[1:3]), tap(*sys.argv[3:5])
print("ok", flush=True)
q, n = [], 0
while True:
    while q and q[0][0] <= time.monotonic():
        _, _, out, d = heapq.heappop(q)
        try: os.write(out, d)
        except OSError: pass
    for s in select.select([a, b], [], [], max(0, q[0][0] - time.monotonic()) if q else None)[0]:
        try:
            while True:
                n += 1
                heapq.heappush(q, (time.monotonic() + 0.01, n, b if s == a else a, os.read(s, 65536)))
        except BlockingIOError: pass
P
cat > $O/stun.py <<'P'
import select, socket, struct
C, S = 0x2112A442, []
for at in ((a, p) for a in ("198.18.0.10", "198.18.0.11") for p in (3478, 19302)):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(at); S.append(s)
while True:
    for s in select.select(S, [], [])[0]:
        d, (ip, p) = s.recvfrom(1500)
        if len(d) >= 20 and d[:2] == b"\0\1":
            b = struct.pack(">HHBBHI", 0x20, 8, 0, 1, p ^ (C >> 16), struct.unpack(">I", socket.inet_aton(ip))[0] ^ C)
            s.sendto(struct.pack(">HH", 0x101, len(b)) + d[4:20] + b, (ip, p))
P
lan() { # ROUTEUR POSTE RESEAU : relie un poste, ou un second routeur, à un routeur
  ip link add lan netns $1 type veth peer name eth0 netns $2
  ip -n $1 addr add $3.1/24 dev lan; ip -n $1 link set lan up
  ip -n $2 addr add $3.10/24 dev eth0; ip -n $2 link set eth0 up; ip -n $2 route add default via $3.1
}
nat() { # ROUTEUR INTERFACE [options] : laisse sortir, ne laisse entrer que les réponses
  local n=$1 i=$2; shift 2
  dans $n iptables -t nat -A POSTROUTING -o $i "$@"
  dans $n iptables -P FORWARD DROP; dans $n iptables -A FORWARD -i lan -j ACCEPT
  dans $n iptables -A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED,DNAT -j ACCEPT
}
box() { # ROUTEUR POSTE NUMERO TYPE
  python3 -I $O/cable.py $I w$3 $1 wan > $O/cable$3.log & PIDS="$PIDS $!"
  until grep -q ok $O/cable$3.log; do sleep .05; done
  ip -n $I addr add 198.18.$3.1/24 dev w$3; ip -n $I link set w$3 up
  ip -n $1 addr add 198.18.$3.9/24 dev wan; ip -n $1 link set wan up; ip -n $1 route add default via 198.18.$3.1
  if [ $4 = double ]; then lan $1 ${T}R 192.168.$3; lan ${T}R $2 10.7.0; nat ${T}R eth0 -j MASQUERADE; else lan $1 $2 192.168.$3; fi
  case $4 in
    4g) nat $1 wan -j MASQUERADE --random-fully;;
    plage) nat $1 wan -p udp -j MASQUERADE --to-ports 16384-32767;;
    *) nat $1 wan -j MASQUERADE;;
  esac
  case $4 in
    repond) ;;
    dmz) dans $1 iptables -t nat -A PREROUTING -i wan -j DNAT --to 192.168.$3.77;;
    *) dans $1 iptables -A INPUT -i wan -m conntrack --ctstate NEW -j DROP;;
  esac
  mkdir -p /etc/netns/$2
  printf '127.0.0.1 localhost\n198.18.0.10 stun.cloudflare.com router.bittorrent.com\n198.18.0.11 stun.l.google.com\n' > /etc/netns/$2/hosts
}
box ${T}A ${T}a 2 $HOTE; box ${T}B ${T}b 3 $INVITE
dans $I python3 -I $O/stun.py & PIDS="$PIDS $!"
[ $MODE = id ] && { dans $I $BIN/examples/annuaire 198.18.0.10 100 > $O/annuaire.log 2>&1 & PIDS="$PIDS $!"; }
sleep .5; export RUST_LOG=info,vifdesk_engine=debug; mkfifo $O/codes; exec 9<> $O/codes
VIFDESK_DIR=$O/h $BIN/vifdesk internet on > /dev/null
VIFDESK_DIR=$O/h dans ${T}a $BIN/examples/sonde hote motdepasse-essai 47110 < $O/codes > $O/hote.log 2>&1 & PIDS="$PIDS $!"
attend() { for i in $(seq $(($3 * 5))); do grep -qE "$1" $2 && return; sleep .2; done; false; } # MOTIF JOURNAL SECONDES
if [ $MODE = id ]; then attend 'Listing\(Listed' $O/hote.log 20 || echo "hôte absent de l'annuaire"; A=$(sed -nE 's/^id (.*) port.*/\1/p' $O/hote.log)
else attend 'Invite\(Code' $O/hote.log 12; A=$(grep -oP 'Invite\(Code\("\K[^"]+' $O/hote.log | tail -1); fi
for n in 1 2; do
  [ $MODE = code ] && [ $n = 2 ] && break
  VIFDESK_DIR=$O/c timeout 60 ip netns exec ${T}b $BIN/examples/sonde client "$A" motdepasse-essai 0 < /dev/null > $O/invite$n.log 2>&1 & C=$!; PIDS="$PIDS $C"
  if [ $MODE = code ] && attend 'GiveCode|liaison|Error' $O/invite$n.log 10 && grep -q GiveCode $O/invite$n.log; then
    sleep ${4:-6}; grep -oP 'GiveCode\("\K[^"]+' $O/invite$n.log >&9; D=$(date +%s%N)
    attend 'première image|Error' $O/invite$n.log 40
    printf '%s, %s chez l%shôte et %s chez l%sinvité : %s, %s ms après le code retour\n' $MODE $HOTE "'" $INVITE "'" "$(grep -oE 'première image|Error.*' $O/invite$n.log || echo 'RIEN')" $((($(date +%s%N) - D) / 1000000))
  else
    wait $C; printf "%s, %s chez l'hôte et %s chez l'invité : %s\n" $MODE $HOTE $INVITE "$(grep -oE 'première image.*en [0-9.]+|Error.*' $O/invite$n.log || echo RIEN)"
  fi
done
rm -f $O/codes; echo "journaux : $O"
