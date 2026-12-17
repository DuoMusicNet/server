#!/bin/bash
# Provision a new node or upgrade an installation managed by this kit.
# Existing configuration, media and databases are retained.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
libraries=0
if [ "$#" -eq 1 ] && [ "$1" = --bibliotecas ];then
  libraries=1
elif [ "$#" -gt 0 ];then
  echo 'Uso: sudo bash instalar.sh [--bibliotecas]' >&2
  exit 2
fi
if [ "$(id -u)" -ne 0 ];then echo "Ejecuta este instalador con sudo en el servidor de música." >&2;exit 1;fi
for tool in systemctl runuser ffmpeg ffprobe python3 sha256sum; do
  command -v "$tool" >/dev/null || { echo "Falta $tool en el equipo de destino." >&2;exit 1; }
done
[ "$(ps -p 1 -o comm=)" = systemd ]
sha256sum --quiet -c SHA256SUMS
case "$(uname -m)" in
  x86_64) arch=amd64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) echo 'Arquitectura de Linux no admitida.' >&2;exit 1 ;;
esac
test "$(cat ARCH)" = "$arch" || { echo "Descarga el paquete $arch." >&2;exit 1; }
base=/opt/duomusic-node
data=/var/lib/duomusic-node
etc=/etc/duomusic-node
if [ -e /etc/duomusic-platform/platform.env ];then
  echo 'Este equipo ya aloja la plataforma pública. Usa un equipo independiente para la música.' >&2;exit 1
fi
old=
if [ -L "$base/current" ];then
  old=$(readlink -f "$base/current")
  case "$old" in "$base"/releases/*) ;; *) echo 'La instalación existente no pertenece a este asistente.' >&2;exit 1;;esac
  test -x "$old/duomusic-core" && test -r "$etc/node.env" && test -s "$data/core.sqlite" || exit 1
  if [ ! -d web ] && grep -Fxq 'WEB_DIR=/opt/duomusic-node/current/web' "$etc/node.env";then
    echo 'Este perfil utiliza la web completa. Selecciona el paquete de esa edición.' >&2;exit 1
  fi
else
  for f in "$etc/node.env" "$base/current" "$data/core.sqlite" /etc/systemd/system/duomusic-node.service;do
    if [ -e "$f" ];then echo "Hay una instalación previa en $f. Se conserva sin modificar." >&2;exit 1;fi
  done
  python3 - <<'PY'
import socket
for port in [3000,3101]:
    try:
        with socket.socket() as s:
            s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
            s.bind(('127.0.0.1',port))
            s.listen(1)
    except OSError:raise SystemExit(f'El puerto local {port} ya está ocupado.')
PY
fi
if ! id -u duomusic-node >/dev/null 2>&1;then
  useradd --system --home-dir "$data" --user-group --shell /usr/sbin/nologin duomusic-node
fi
install -d -m 755 "$base" "$base/releases"
install -d -m 750 -o root -g duomusic-node "$etc"
install -d -m 700 -o duomusic-node -g duomusic-node "$data"
if [ -z "$old" ];then libraries=1;fi
prepare_libraries() {
  # Never evaluate private configuration as shell code or change permissions
  # on an existing music directory. Only provision the two dedicated targets.
  python3 - "$1" "$2" <<'PY'
import os, pwd, re, stat, sys
from pathlib import Path
source, target = map(Path, sys.argv[1:])
home = Path('/srv/duomusic-node')
music = home / 'music'
base = home / 'libraries'
if source.is_symlink() or not source.is_file():
    raise SystemExit('Se necesita una configuración local normal.')
text = source.read_bytes().decode('utf-8')
for key, value in [('MUSIC_DIR', music), ('LIBRARY_BASE_DIR', base), ('DUOMUSIC_LIBRARY_HOME', home)]:
    pattern = re.compile(r'^[ \t]*' + key + r'[ \t]*=(.*)$', re.M)
    found = pattern.findall(text)
    if found == [str(value)]:
        continue
    if key == 'MUSIC_DIR' or found not in ([], ['']):
        raise SystemExit(f'Se conserva tu {key} personalizado. Actualiza sin --bibliotecas y revisa LEEME.md.')
    if found:
        text = pattern.sub(f'{key}={value}', text)
    else:
        text += ('' if text.endswith('\n') else '\n') + f'{key}={value}\n'
account = pwd.getpwnam('duomusic-node')
for path, owner, group, mode in [
    (home.parent, 0, 0, 0o755), (home, 0, 0, 0o755), (music, 0, account.pw_gid, 0o750),
    (base, account.pw_uid, account.pw_gid, 0o750),
    (music / 'Subidas', account.pw_uid, account.pw_gid, 0o750),
]:
    try:
        path.mkdir(mode=mode)
    except FileExistsError:
        pass
    else:
        os.chown(path, owner, group)
        path.chmod(mode)
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != owner or info.st_mode & 0o022:
        raise SystemExit(f'Revisa la propiedad y los permisos de {path}. Se conserva sin modificar.')
target.write_bytes(text.encode('utf-8'))
PY
  for folder in /srv/duomusic-node/music/Subidas /srv/duomusic-node/libraries;do
    runuser -u duomusic-node -- sh -ec 'test -r "$1" && test -w "$1" && test -x "$1"' sh "$folder" || {
      echo "Faltan permisos del usuario duomusic-node en $folder." >&2
      exit 1
    }
  done
}
rev=$(sha256sum SHA256SUMS | cut -c1-16)
dest="$base/releases/$rev"
if [ ! -e "$dest" ];then
  tmp=$(mktemp -d "$base/releases/tmp.XXXXXX")
  cp -R duomusic-core duomusic direct.py upgrade.py release.pub duomusic-upgrade.socket duomusic-upgrade@.service licenses build.json duomusic-node.service duomusic-direct.service "$tmp/"
  if [ -d web ];then cp -R web "$tmp/";fi
  chown -R root:root "$tmp"
  find "$tmp" -type d -exec chmod 755 {} +
  find "$tmp" -type f -exec chmod 644 {} +
  chmod 755 "$tmp/duomusic-core" "$tmp/duomusic"
  mv -T "$tmp" "$dest"
else
  cmp "$dest/duomusic-core" duomusic-core
fi
if [ -n "$old" ] && [ "$dest" != "$old" ];then
  snapshot="$data/antes-de-$rev-$(date -u +%Y%m%d-%H%M%S)"
  runuser -u duomusic-node -- env DATA_DIR="$data" "$old/duomusic-core" backup create "$snapshot" >/dev/null
  runuser -u duomusic-node -- env DATA_DIR="$data" "$old/duomusic-core" backup verify "$snapshot" >/dev/null
  echo "Copia de los datos del nodo verificada en $snapshot"
fi
activate() {
  ln -s "$1" "$base/new-$rev"
  mv -Tf "$base/new-$rev" "$base/current"
  for unit in duomusic-node duomusic-direct;do
    install -m 644 "$1/$unit.service" "/etc/systemd/system/$unit.service"
  done
  systemctl daemon-reload
}
ready() {
  local ok=0
  for n in {1..40};do
    if systemctl is-active --quiet duomusic-node && runuser -u duomusic-node -- env CORE_LISTEN="$(sed -n 's/^CORE_LISTEN=//p' "$etc/node.env")" "$base/current/duomusic-core" --healthcheck >/dev/null 2>&1;then ok=1;break;fi
    sleep 1
  done
  [ "$ok" = 1 ]
}
changed=0
staging=$(mktemp -d "$etc/.install.XXXXXXXX")
cleanup_install() {
  local result=$?
  trap - EXIT
  if [ "$result" -ne 0 ] && [ "$changed" = 1 ];then
    echo 'El inicio ha fallado. Se conservan los datos originales.' >&2
    if [ -n "$old" ];then
      if [ -f "$staging/environment" ] && cmp -s "$staging/expected" "$etc/node.env";then
        mv -Tf "$staging/environment" "$etc/node.env"
      fi
      activate "$old"
      systemctl restart duomusic-node
    else
      systemctl stop duomusic-node
    fi
  fi
  rm -f "$staging/environment" "$staging/expected" "$staging/next"
  rmdir "$staging"
  exit "$result"
}
trap cleanup_install EXIT
if [ "$libraries" = 1 ];then
  config=node.env
  if [ -n "$old" ];then
    test ! -L "$etc/node.env"
    cp -p "$etc/node.env" "$staging/environment"
    config="$staging/environment"
  fi
  prepare_libraries "$config" "$staging/expected"
  if [ -z "$old" ] || ! cmp -s "$config" "$staging/expected";then
    install -m 640 -o root -g duomusic-node "$staging/expected" "$staging/next"
    if [ -n "$old" ];then cmp -s "$config" "$etc/node.env";fi
    mv -Tf "$staging/next" "$etc/node.env"
    changed=1
  fi
fi
if [ "$old" != "$dest" ];then
  changed=1
  activate "$dest"
fi
systemctl enable duomusic-node >/dev/null
if [ "$changed" = 1 ] || ! systemctl is-active --quiet duomusic-node;then
  systemctl restart duomusic-node
fi
ready
changed=0
trap - EXIT
rm -f "$staging/environment" "$staging/expected"
rmdir "$staging"
echo 'DuoMusic está activo. La configuración privada se encuentra en /etc/duomusic-node/node.env.'
if grep -Fxq 'DUOMUSIC_LIBRARY_HOME=/srv/duomusic-node' "$etc/node.env";then
  echo 'Para gestionar bibliotecas y subir música, abre https://web.duomusic.net/libraries con tu cuenta de propietario.'
fi
assistant="$base/current/duomusic"
command_name=/usr/local/bin/duomusic
if [ ! -e "$command_name" ] && [ ! -L "$command_name" ];then
  mkdir -p /usr/local/bin
  ln -s "$assistant" "$command_name"
fi
if [ "$(readlink "$command_name" || true)" = "$assistant" ] || cmp -s "$assistant" "$command_name";then
  command_name=duomusic
fi
if [ "$command_name" != duomusic ];then
  echo 'Se conserva el comando duomusic que ya existía en el sistema.'
  command_name="$assistant"
fi
echo "Para configurar el servidor en cualquier momento, ejecuta sudo $command_name"
if [ -n "$old" ];then
  echo 'Se han conservado la configuración y las cuentas del nodo.'
  exit 0
fi
if [ -t 0 ] && [ -t 1 ];then
  echo
  echo '1. Vincular con DuoMusic y escuchar en la web (recomendado)'
  echo '2. Crear solo el administrador local'
  echo '3. Configurar más adelante'
  read -r -p 'Elige una opción [1]: ' option || exit 0
  case "$option" in
    1|'') exec "$assistant" ;;
    2) exec "$assistant" local ;;
    3) exit 0 ;;
    *) echo "Configuración aplazada. Para continuar, ejecuta sudo $command_name" ;;
  esac
fi
