#!/bin/bash
# Deux postes sur un Internet simulé, chacun derrière sa box, qui entrent l'un chez l'autre à tour de rôle. À lancer en root, après
# `cargo build --profile fast --workspace --bins --examples`.
#   deux-box.sh code|id BOX_A BOX_B
# Box : simple (jette en silence tout paquet inconnu), repond (y répond), dmz (le confie à un appareil), plage (n'a qu'une partie des
# ports), plage+repond, plage+dmz, 4g (change de port à chaque correspondant), double (un second routeur derrière la box). Avec « court- »
# devant : la box oublie en COURT secondes (12) ce qui n'a plus de trafic. Avec « sourd- » : elle jette les paquets de courte portée.
# « mini » : elle n'a que 64 ports, donc ne garde presque jamais le nôtre. Avec « op- » devant : ce type est celui d'un routeur de
# l'opérateur, derrière une box simple. Free (adresse partagée) : plage ou plage+repond. SFR fibre : op-mini, op-plage ou op-4g.
# SAUTS=5 : ce routeur est à 7 sauts au lieu de 3.
# SUITE : ce qui se passe, dans l'ordre. « BA » : B entre chez A. « xBA » : B demande à entrer puis renonce, et son code est saisi trop
#   tard. « oBA » : B reprend la première invitation de A. « RA » : Vifdesk est relancé chez A. « cBA » : il l'est pendant que B attend A. « ++ » : les deux sens ensemble.
# ATTENTE : secondes avant de saisir un code (3). ESSAI : secondes laissées à une liaison (14). DUREE : d'une session, en ms (3000).
# PAUSE : secondes entre deux étapes (3). LOIN : machines entre les deux box (8), 1 pour deux abonnés voisins. BIN : dossier des programmes ; BINA et BINB, pour deux
# versions différentes. DISPLAY : écran à partager.
# SIX=1 : les box donnent aussi une adresse IPv6, et n'y laissent entrer que les réponses. COUPE=4 ou 6 : rien ne passe entre elles en IPv4 ou en IPv6.
#   Le noyau d'un conteneur est parfois sans IPv6 : voir `ipv6.sh`.
# Plusieurs à la fois : NOM différent pour chacun, quatre au plus. Rien ne reste après l'essai, sauf les journaux, dont il donne le dossier.
MODE=$1; CHEZ_A=$2; CHEZ_B=$3; T=${NOM:-b}; BIN=${BIN:-${CARGO_TARGET_DIR:-target}/fast}; O=$(mktemp -d); I=${T}I
NS="$I ${T}A ${T}B ${T}2 ${T}3 ${T}a ${T}b"; PIDS=""
fin() {
  exec 8>&- 9>&-; kill $PIDS 2>/dev/null; sleep .3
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
lien6() { # HAUT INTERFACE BAS INTERFACE RESEAU : relie en IPv6, de haut en bas
  ip -n $1 addr add $5::1/64 dev $2 nodad; ip -n $3 addr add $5::2/64 dev $4 nodad; ip -n $3 route add default via $5::1
}
six() { # ROUTEUR POSTE NUMERO DOUBLE
  local r=2a0f:$3 n
  for n in $I $1 $T$3; do dans $n sysctl -qw net.ipv6.conf.all.forwarding=1; done
  lien6 $I w$3 $1 wan $r:1; ip -n $I route add $r::/32 via $r:1::2
  if [ "$4" ]; then
    lien6 $1 lan $T$3 eth0 $r:2; lien6 $T$3 lan $2 eth0 $r:3; ip -n $1 route add $r:3::/64 via $r:2::2
  else lien6 $1 lan $2 eth0 $r:3; fi
  dans $1 ip6tables -P FORWARD DROP; dans $1 ip6tables -A FORWARD -i lan -j ACCEPT
  dans $1 ip6tables -A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
}
box() { # ROUTEUR POSTE NUMERO TYPE
  python3 -I $O/cable.py $I w$3 $1 wan > $O/cable$3.log & PIDS="$PIDS $!"
  until grep -q ok $O/cable$3.log; do sleep .05; done
  ip -n $I addr add 198.18.$3.1/24 dev w$3; ip -n $I link set w$3 up
  ip -n $1 addr add 198.18.$3.9/24 dev wan; ip -n $1 link set wan up; ip -n $1 route add default via 198.18.$3.1
  case $4 in op-*) dans $1 iptables -t mangle -A PREROUTING -i lan -j TTL --ttl-dec ${SAUTS:-1}; set -- $1 $2 $3 ${4#op-} op;; esac
  local D=$5; [ $4 = double ] && D=1
  if [ "$D" ]; then lan $1 $T$3 192.168.$3; lan $T$3 $2 10.7.0; nat $T$3 eth0 -j MASQUERADE; else lan $1 $2 192.168.$3; fi
  [ "$SIX" ] && six $1 $2 $3 $D
  case $4 in sourd-*) dans $1 iptables -A FORWARD -o wan -m ttl --ttl-lt 8 -j DROP; set -- $1 $2 $3 ${4#sourd-};; esac
  case $4 in court-*) dans $1 sysctl -qw net.netfilter.nf_conntrack_udp_timeout=${COURT:-12} net.netfilter.nf_conntrack_udp_timeout_stream=${COURT:-12}; set -- $1 $2 $3 ${4#court-};; esac
  case $4 in
    4g*) nat $1 wan -j MASQUERADE --random-fully;;
    mini*) nat $1 wan -p udp -j MASQUERADE --to-ports 17000-17063;;
    plage*) nat $1 wan -p udp -j MASQUERADE --to-ports 16384-32767;;
    *) nat $1 wan -j MASQUERADE;;
  esac
  case $4 in
    *repond) ;;
    *dmz) dans $1 iptables -t nat -A PREROUTING -i wan -j DNAT --to 192.168.$3.77;;
    *) dans $1 iptables -A INPUT -i wan -m conntrack --ctstate NEW -j DROP;;
  esac
  mkdir -p /etc/netns/$2
  printf '127.0.0.1 localhost\n198.18.0.10 stun.cloudflare.com router.bittorrent.com\n198.18.0.11 stun.l.google.com\n' > /etc/netns/$2/hosts
}
box ${T}A ${T}a 2 $CHEZ_A; box ${T}B ${T}b 3 $CHEZ_B
[ "$COUPE" = 4 ] && dans $I iptables -A FORWARD -p udp -j DROP
[ "$COUPE" = 6 ] && dans $I ip6tables -A FORWARD -p udp -j DROP
dans $I python3 -I $O/stun.py & PIDS="$PIDS $!"
[ $MODE = id ] && { dans $I $BIN/examples/annuaire 198.18.0.10 100 > $O/annuaire.log 2>&1 & PIDS="$PIDS $!"; }
sleep .5; export RUST_LOG=info,vifdesk_engine=debug
attend() { for i in $(seq $(($3 * 5))); do grep -qE "$1" $2 && return; sleep .2; done; false; } # MOTIF JOURNAL SECONDES
declare -A N=([A]=a [B]=b) F=([A]=8 [B]=9)
mkfifo $O/cA $O/cB; exec 8<> $O/cA 9<> $O/cB
for p in A B; do VIFDESK_DIR=$O/$p $BIN/vifdesk internet on > /dev/null; done
declare -A H
hote() { local v=BIN$1; VIFDESK_DIR=$O/$1 ip netns exec $T${N[$1]} ${!v:-$BIN}/examples/sonde hote motdepasse-essai 47110 < $O/c$1 >> $O/hote$1.log 2>&1 & H[$1]=$!; PIDS="$PIDS $!"; }
hote A; hote B
for p in A B; do attend 'Invite\(Code' $O/hote$p.log 12 || echo "pas d'invitation chez $p"; done
[ $MODE = id ] && for p in A B; do attend 'Listing\(Listed' $O/hote$p.log 25 || echo "$p absent de l'annuaire"; done
cible() { # HOTE : ce que saisit l'invité
  [ -n "$VIEUX" ] && { grep -oP 'Invite\(Code\("\K[^"]+' $O/hote$1.log | head -1; return; }
  if [ $MODE = id ]; then sed -nE 's/^id (.*) port.*/\1/p' $O/hote$1.log | tail -1; else grep -oP 'Invite\(Code\("\K[^"]+' $O/hote$1.log | tail -1; fi
}
session() { # NUMERO SENS : une session, son résultat dans $O/r$1
  local k=$1 sens=$2 c h A J C D0 D f quoi R=""
  c=${sens:0:1}; h=${sens:1:1}; local v=BIN$c; A=$(cible $h); J=$O/$k-$sens.log
  mkfifo $O/i$k; exec 7<> $O/i$k; echo "wait ${DUREE:-3000}" >&7
  VIFDESK_DIR=$O/$c ip netns exec $T${N[$c]} ${!v:-$BIN}/examples/sonde client "$A" motdepasse-essai 0 < $O/i$k > $J 2>&1 7>&- 8>&- 9>&- & C=$!; PIDS="$PIDS $C"
  D0=$(date +%s%N); attend 'GiveCode|première image|Error' $J 12
  if grep -q GiveCode $J; then sleep ${ATTENTE:-3}; f=${F[$h]}; grep -oP 'GiveCode\("\K[^"]+' $J >&$f; D=$(date +%s%N); quoi="après le code"; else D=$D0; quoi="sans code"; fi
  if attend 'première image' $J ${ESSAI:-14}; then R="$R $sens $((($(date +%s%N) - D) / 1000000))ms ($quoi);"; sleep $(awk "BEGIN{print ${DUREE:-3000}/1000}"); else R="$R $sens ECHEC $(grep -oE 'Error.*' $J | cut -c1-60);"; fi
  exec 7>&-; for z in 1 2 3 4 5 6 7 8 9 10; do kill -0 $C 2>/dev/null || break; sleep .2; done; kill $C 2>/dev/null; wait $C 2>/dev/null; true
  echo "$R" > $O/r$k
}
R="$CHEZ_A/$CHEZ_B :"; k=0
for sens in ${SUITE:-BA AB BA AB}; do
  k=$((k+1))
  case $sens in
    R?) p=${sens:1:1}; kill ${H[$p]}; sleep ${ARRET:-2}; n=$(grep -c 'Invite(Code' $O/hote$p.log); hote $p; for i in $(seq 60); do [ $(grep -c 'Invite(Code' $O/hote$p.log) -gt $n ] && break; sleep .2; done; R="$R (relance $p);"; continue;;
    c??) c=${sens:1:1}; h=${sens:2:1}; A=$(cible $h); J=$O/$k-$sens.log; kill ${H[$h]}; sleep 1 # le poste revient alors que l'autre l'attend
      VIFDESK_DIR=$O/$c ip netns exec $T${N[$c]} $BIN/examples/sonde client "$A" motdepasse-essai 0 < /dev/null > $J 2>&1 8>&- 9>&- & C=$!
      sleep ${ABSENT:-9}; hote $h; D=$(date +%s%N)
      attend 'première image|Error' $J ${ESSAI:-25}; R="$R retour de $h : $(grep -oE 'première image|Error.*' $J | cut -c1-60) $((($(date +%s%N) - D) / 1000000))ms;"; kill $C 2>/dev/null; wait $C 2>/dev/null;;
    o??) VIEUX=1 session $k ${sens:1}; R="$R (ancienne)$(cat $O/r$k)";;
    x??) c=${sens:1:1}; h=${sens:2:1}; A=$(cible $h); J=$O/$k-$sens.log
      VIFDESK_DIR=$O/$c ip netns exec $T${N[$c]} $BIN/examples/sonde client "$A" motdepasse-essai 0 < /dev/null > $J 2>&1 8>&- 9>&- & C=$!
      attend GiveCode $J 12; sleep 2; kill $C; wait $C 2>/dev/null; sleep ${ABANDON:-20}; f=${F[$h]}; grep -oP 'GiveCode\("\K[^"]+' $J >&$f; R="$R (abandon $c);";;
    ++) session $k BA & X=$!; k=$((k+1)); session $k AB & wait $X $!; R="$R ensemble[$(cat $O/r$((k-1)) $O/r$k | tr '\n' ' ')]";;
    *) session $k $sens; R="$R$(cat $O/r$k)";;
  esac
  sleep ${PAUSE:-3}
done
echo "$R $O"; exec 8>&-
