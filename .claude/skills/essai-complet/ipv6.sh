#!/bin/bash
# Lance `deux-box.sh` dans une machine virtuelle, quand le noyau d'ici est sans IPv6 (pas de /proc/net/if_inet6).
#   SIX=1 COUPE=4 ESSAI=40 ipv6.sh id repond repond          sortie complète sur le port série, une minute environ
# Demande qemu-system-x86, busybox-static, cpio, zstd et kmod, et télécharge un noyau d'Ubuntu la première fois dans VM (200 Mo).
# Le disque de la machine virtuelle est celui-ci, en lecture seule : ses journaux disparaissent avec elle.
ICI=$(cd "$(dirname "$0")" && pwd); D=${VM:-/var/tmp/vifdesk-vm}; K=${NOYAU:-6.8.0-41-generic}; X=$D/x; BIN=$(cd ${BIN:-${CARGO_TARGET_DIR:-target}/fast} && pwd)
if [ ! -f $D/init.gz ]; then
  mkdir -p $D/deb $D/init/{bin,mod,proc,sys,dev} && cd $D/deb || exit 1
  apt-get download linux-image-unsigned-$K linux-modules-$K linux-modules-extra-$K || exit 1
  for p in *.deb; do dpkg-deb -x $p $X; done
  depmod -b $X $K; cp /bin/busybox $D/init/bin/
  for m in fs/netfs/netfs net/9p/9pnet net/9p/9pnet_virtio fs/9p/9p fs/overlayfs/overlay; do zstd -dqf $X/lib/modules/$K/kernel/$m.ko.zst -o $D/init/mod/${m##*/}.ko; done
  cat > $D/init/init <<'P'
#!/bin/busybox sh
B=/bin/busybox; $B mount -t proc p /proc; $B mount -t sysfs s /sys; $B mount -t devtmpfs d /dev
for m in netfs 9pnet 9pnet_virtio 9p overlay; do $B insmod /mod/$m.ko; done
$B mkdir -p /bas /haut /r; $B mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576,cache=loose h /bas || $B poweroff -f
$B mount -t tmpfs t /haut; $B mkdir /haut/u /haut/w; $B mount -t overlay o -o lowerdir=/bas,upperdir=/haut/u,workdir=/haut/w /r
$B mount -t proc p /r/proc; $B mount -t sysfs s /r/sys; $B mount -t devtmpfs d /r/dev; $B mkdir -p /r/dev/pts /r/dev/shm
$B mount -t devpts q /r/dev/pts; $B mount -t tmpfs t /r/dev/shm; $B mount -t tmpfs t /r/run
S=$($B sed -n 's/.*script=\([^ ]*\).*/\1/p' /proc/cmdline); X=$($B sed -n 's/.*modules=\([^ ]*\).*/\1/p' /proc/cmdline)
$B mkdir -p /r/lib/modules; $B mount -o bind /r$X /r/lib/modules
$B chroot /r /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root /bin/bash $S
$B poweroff -f
P
  chmod +x $D/init/init; (cd $D/init && find . | cpio -o -H newc --quiet | gzip -1) > $D/init.gz
fi
{
  # Le noyau ne trouve pas `modprobe` de lui-même : il est hors de sa racine.
  echo 'for m in veth nf_tables nft_compat nft_chain_nat nft_nat nft_masq nft_ct nf_conntrack xt_conntrack xt_MASQUERADE xt_nat xt_HL xt_hl xt_tcpudp; do modprobe $m 2>/dev/null; done'
  echo 'ip link set lo up; cd /tmp; rm -f /tmp/.X62-lock; Xvfb :62 -screen 0 640x480x24 -nolisten tcp >/dev/null 2>&1 & sleep 3; export DISPLAY=:62 TMPDIR=/tmp'
  for v in SIX COUPE ESSAI ATTENTE SUITE SAUTS LOIN DUREE PAUSE; do [ "${!v}" ] && echo "export $v='${!v}'"; done
  echo "BIN=$BIN bash $ICI/deux-box.sh $*; grep -hE 'liaison|^Error' /tmp/tmp.*/[0-9]*-*.log"
} > $D/script.sh
exec timeout ${DELAI:-240} qemu-system-x86_64 -accel tcg,thread=multi -cpu max -smp 4 -m 3072 -nographic -no-reboot -nic none \
  -kernel $X/boot/vmlinuz-$K -initrd $D/init.gz -append "console=ttyS0 quiet loglevel=3 mitigations=off script=$D/script.sh modules=$X/lib/modules" \
  -fsdev local,id=h,path=/,security_model=none,readonly=on,multidevs=remap -device virtio-9p-pci,fsdev=h,mount_tag=h < /dev/null
