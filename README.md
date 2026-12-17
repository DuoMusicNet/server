<p align="center"><img src="https://raw.githubusercontent.com/DuoMusicNet/.github/main/profile/duomusic.png" width="72" height="72" alt=""></p>

# DuoMusic Server

Servidor de música autohospedado en Rust. Indexa tus carpetas, sirve el audio desde tu equipo y conserva usuarios, permisos y playlists en SQLite.

[![Pruebas](https://github.com/DuoMusicNet/server/actions/workflows/ci.yml/badge.svg)](https://github.com/DuoMusicNet/server/actions/workflows/ci.yml)
[![Licencia MIT](https://img.shields.io/badge/licencia-MIT-8758ed)](LICENSE)

[English](README.en.md) · [Aplicaciones](https://github.com/DuoMusicNet/clients) · [Instalación Linux](packaging/node/LEEME.md) · [API](docs/openapi.json) · [SDK para módulos](sdk/node/README.md)

## Qué puedes hacer

- Escuchar archivos locales, explorar artistas y álbumes, editar playlists, subir música y habilitar descargas por biblioteca.
- Usar varias cuentas locales y decidir si cada persona puede tener una o varias reproducciones simultáneas.
- Cambiar de dispositivo con Connect o crear una Jam con un solo altavoz o varias salidas.
- Vincular opcionalmente el nodo a una cuenta general de [DuoMusic](https://web.duomusic.net/) y resolver las canciones de una playlist compartida en las fuentes a las que tengas acceso.
- Añadir catálogos y otras funciones con módulos HTTP. El servidor no necesita Node.js. El SDK de ejemplo y las pruebas de integración sí lo usan.

## Probarlo con Docker

Desde la raíz del proyecto, con Bash y Docker Buildx, crea un directorio para tus canciones y un volumen para los datos. El ejemplo deja el servicio accesible solo desde este equipo.

```bash
mkdir -p music
docker build --target node -t duomusic-server .
docker volume create duomusic-data
docker run -d --name duomusic \
  --publish 127.0.0.1:3000:3000 \
  --mount type=volume,source=duomusic-data,target=/data \
  --mount "type=bind,source=$PWD/music,target=/music,readonly" \
  duomusic-server
curl -fsS http://127.0.0.1:3000/health
```

Crea el primer administrador local. La contraseña viaja por la entrada estándar.

```bash
read -r -s -p 'Contraseña local de admin (8 caracteres como mínimo) ' clave
printf '\n'
printf '%s\n' "$clave" | docker exec -i duomusic duomusic-core user add admin --admin --password-stdin
unset clave
docker exec duomusic duomusic-core user list
```

Prueba `GET /api/v1` y consulta [la guía de API](docs/API.md) para iniciar sesión. Para usar otros dispositivos, configura HTTPS en el origen del servidor. El montaje de música de este ejemplo es de solo lectura y el usuario del contenedor tiene UID 10001.

## Instalar en Linux

Los [paquetes de servidor](https://github.com/DuoMusicNet/server/releases) se generan para x86-64 y ARM64 al publicar una versión. Si todavía no hay una versión para tu equipo, sigue la guía de [compilación y empaquetado](packaging/node/COMPILAR.md).

Tras instalar con systemd puedes usar el asistente de consola.

```sh
sudo duomusic local
sudo duomusic estado
sudo duomusic nombre "Casa"
sudo duomusic crear-biblioteca "Conciertos"
sudo duomusic bibliotecas
sudo duomusic escanear
```

El servidor expone una API y una consola. La ruta `/manage` y la aplicación web alojada quedan fuera de esta distribución. Usa [un cliente nativo](https://github.com/DuoMusicNet/clients) con el origen HTTPS del servidor. Para vincular una cuenta general, ejecuta `sudo duomusic vincular` en el equipo de música y aprueba el enlace temporal.

## Desarrollo

Se necesitan Rust 1.98, herramientas de compilación de C, FFmpeg y FFprobe. El siguiente ejemplo funciona en Linux y macOS. Elige una carpeta de música propia y mantén la base de datos fuera del árbol de fuentes.

```bash
cargo build --manifest-path core-rust/Cargo.toml --release --locked
export DATA_DIR="$HOME/.local/share/duomusic-test" MUSIC_DIR="$PWD/music"
export CORE_LISTEN=127.0.0.1:3000 PUBLIC_URL=http://127.0.0.1:3000
mkdir -p "$MUSIC_DIR"
bin=core-rust/target/release/duomusic-core
"$bin" --capabilities
"$bin"
```

Para crear un usuario desde otra terminal, usa las mismas variables y `duomusic-core user add admin --admin --password-stdin`. También puedes usar `duomusic-core setup-code` con [la API de alta](docs/API.md). El comando devuelve una credencial temporal que debes mantener en privado.

| Ruta | Contenido |
| --- | --- |
| [core-rust](core-rust) | Servicio de música, base de datos, bibliotecas y sesiones |
| [protocol](core-rust/protocol) | Validaciones de origen, rutas admitidas y tipos de transferencia de la API v1 |
| [SDK](sdk/node) | Módulos HTTP y declaraciones TypeScript |
| [Estudio](examples/studio/server.js) | Cuatro segundos de audio generado, búsqueda, letra y solicitudes simuladas |
| [Complementos](docs/PLUGINS.md) | Conectar un servicio y probar su contrato |
| [Connect](docs/CONNECT.md) | Protocolo de reproducción y colas remotas |
| [Pruebas](CONTRIBUTING.md) | Cómo validar y proponer un cambio |

El modo local funciona sin una cuenta de la plataforma. Los servicios centrales de cuentas y pasarela se operan por separado. Se conservan identificadores de protocolo de DoubleMusic para mantener la compatibilidad con los clientes existentes.

## Licencia

El código propio del servidor y el SDK se distribuye con [licencia MIT](LICENSE). Las dependencias conservan sus licencias originales. El nombre y el icono de DuoMusic identifican al proyecto.
