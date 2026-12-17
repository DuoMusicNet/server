# Crear un plugin para DuoMusic Server

Un plugin, también llamado módulo o complemento, es un servicio HTTP independiente. Puedes programarlo en Node.js, Python, Rust o cualquier otro lenguaje. El reproductor habla con DuoMusic Server. El nodo consulta el módulo con su propia clave y entrega los resultados al usuario según sus permisos.

[Ejemplo en Node.js](../examples/module/server.js) · [Comprobador local](../examples/module/check.js) · [Contrato OpenAPI del módulo](module-openapi.json) · [Guía completa en inglés](MODULES.md) · [Pruebas del contrato](../test/requests.test.js)

## Probar el ejemplo en dos terminales

Necesitas Node.js 22.13 o posterior, FFmpeg y FFprobe. Desde la raíz de DuoMusic Server ejecuta en la primera terminal

```sh
umask 077
mkdir -p secrets
test -s secrets/demo-module.token || openssl rand -hex 32 > secrets/demo-module.token
MODULE_HOST=127.0.0.1 MODULE_PORT=4000 \
MODULE_TOKEN_FILE="$PWD/secrets/demo-module.token" \
MODULE_DATA_DIR="$PWD/data/demo-module" \
node examples/module/server.js
```

El ejemplo genera cuatro segundos de audio y ofrece una canción, un artista, un álbum, una playlist, una imagen y una letra. No necesita una cuenta de un proveedor.

En otra terminal, desde la misma carpeta, ejecuta la comprobación rápida.

```sh
node examples/module/check.js
```

Deberías ver cinco comprobaciones correctas, desde el manifiesto hasta los primeros 64 bytes de audio. Si prefieres inspeccionar el JSON, la siguiente función pasa la clave a curl por la entrada estándar.

```sh
consulta_modulo() {
  printf 'Authorization: Bearer %s\n' "$(cat secrets/demo-module.token)" |
    curl --silent --show-error --fail --header @- "$@"
}
consulta_modulo http://127.0.0.1:4000/module/v1
consulta_modulo 'http://127.0.0.1:4000/module/v1/catalog/tracks?limit=10&offset=0'
consulta_modulo --range 0-63 http://127.0.0.1:4000/module/v1/audio/track-1 | wc -c
```

La última orden debe mostrar `64`. Detén el proceso de prueba con Ctrl+C. El ejemplo importa utilidades de `src/`. Si vas a crear un proyecto independiente, reutiliza esas dependencias o implementa sus equivalentes en tu servicio.

## Probar tu propio plugin sin instalarlo en DuoMusic

Arranca el servicio de desarrollo en tu equipo. Para un plugin que escucha en el puerto 4100 y lee la clave de `secrets/mi-plugin.token`, usa

```sh
MODULE_PORT=4100 MODULE_TOKEN_FILE="$PWD/secrets/mi-plugin.token" \
node examples/module/check.js
```

El comprobador consulta `http://127.0.0.1:<puerto>/module/v1/`. Solo requiere Node.js, aunque tu plugin esté escrito en otro lenguaje. No crea cuentas ni modifica la configuración de un servidor. La consulta de audio puede hacer que tu plugin cargue una canción de su proveedor. Para aislar la prueba, utiliza una pista propia o sintética.

| Variable opcional | Uso |
| --- | --- |
| `MODULE_PORT` | Puerto local. El valor predeterminado es `4000`. |
| `MODULE_TOKEN_FILE` | Archivo con la misma clave que utiliza tu plugin. El valor predeterminado es `secrets/demo-module.token`. |
| `MODULE_TEST_QUERY` | Texto para probar la búsqueda, por ejemplo, `demo`. |
| `MODULE_TEST_TRACK` | ID interno de la pista que quieres probar, por ejemplo, `pista-42`. Omite el prefijo del servidor. |

El script comprueba las capacidades anunciadas. Si no encuentra una pista, lo indica y omite la ficha y el audio. Repite con `MODULE_TEST_TRACK` para probarlos. Si falla una comprobación, muestra la etapa y termina con código 1. La prueba rápida no cubre carátulas, letras, transcodificación ni permisos de usuarios. Para esos casos consulta el contrato y las pruebas de integración.

## Qué implementar primero

Todas las rutas de esta tabla comienzan por `/module/v1` y comprueban la cabecera `Authorization: Bearer <clave>`. El manifiesto declara las funciones que ofreces. Un punto de partida para un catálogo sencillo sería

```json
{
  "apiVersion": 1,
  "name": "Mi catálogo",
  "capabilities": {
    "browse": true,
    "search": true,
    "audio": true,
    "artwork": false,
    "lyrics": false,
    "download": false
  }
}
```

| Método y ruta | Respuesta |
| --- | --- |
| `GET /` | Manifiesto de capacidades |
| `GET /catalog/tracks` | Página con `items`, `total`, `limit` y `offset` |
| `GET /catalog/tracks/{id}` | Ficha canónica de la pista. También se necesita para resolver búsquedas y favoritos. |
| `GET /catalog/search?q=texto` | Colecciones `tracks`, `albums`, `artists` y `playlists` |
| `GET /catalog/featured` | Álbumes, artistas y playlists destacados |
| `GET /catalog/albums/{id}` | Álbum con su lista `tracks` |
| `GET /catalog/artists/{id}` | Artista, álbumes y pistas |
| `GET /catalog/playlists/{id}` | Playlist con sus pistas |
| `GET` y `HEAD /audio/{id}` | Bytes de audio con tipo real, tamaño y soporte para saltar a otra posición |
| `GET /playback/{id}` | Opcional. Rendición protegida `{drm:'clearkey',keys:{kid:clave},manifest,info}`; `404` cuando no la ofrezcas |
| `GET` y `HEAD /artwork/{id}` | Imagen si declaras `artwork` |
| `GET /lyrics/{id}` | Letra si declaras `lyrics` |

Consulta [la tabla completa de rutas](MODULES.md#module-routes) para listados por tipo, paginación y detalles. Si no hay resultados, devuelve las colecciones vacías.

Una pista del plugin puede tener esta forma

```json
{
  "id": "pista-42",
  "title": "Una canción",
  "artist": "Mi grupo",
  "artistId": "grupo-1",
  "album": "Primer disco",
  "albumId": "disco-1",
  "duration": 215
}
```

Usa identificadores estables de 1 a 120 letras ASCII, números, guiones o guiones bajos. El módulo devuelve `pista-42` y, si el nombre interno del origen es `demo`, el núcleo entrega `demo:pista-42` al cliente. No introduzcas el prefijo dos veces. La duración se expresa en segundos. Usa `coverId` y `imageId` para imágenes cuando estén disponibles.

Devuelve el audio directamente. Implementa `Range`, `If-Range` y `Content-Range` para poder buscar y reanudar. Las descargas persistentes son opcionales y necesitan tanto `audio` como `download` y el permiso del usuario. Mantén las credenciales del proveedor dentro del módulo. No incluyas claves en URL, registros, metadatos ni respuestas de error.

## Conectarlo al servidor


1. Ejecuta el módulo donde pueda alcanzarlo el nodo. Si los dos procesos comparten el mismo equipo y red, usa `http://127.0.0.1:4000`. Desde un contenedor o equipo diferente, utiliza la dirección a la que pueda llegar el nodo.
2. En la instalación Linux gestionada añade el origen exacto a `ADDON_ORIGINS` en `/etc/duomusic-node/node.env`, separado por comas si ya hay otros. Introduce solo esquema, host y puerto. El núcleo añade `/module/v1`. Reinicia el nodo para aplicar un cambio en la lista de orígenes permitidos.
3. En [Mis servidores](https://web.duomusic.net/servers) entra en **Gestionar → Complementos → Añadir complemento**. Selecciona el origen, asigna un nombre e identificador y proporciona la clave del módulo. Si quieres que la clave permanezca en el nodo, configura el complemento desde su panel local.
4. Elige la fuente en el reproductor. Verifica búsqueda, reproducción, salto temporal, favorito y playlist. Si compartes el servidor, concede acceso a esa fuente al invitado.
5. Detén el módulo durante la prueba y comprueba que la biblioteca local siga funcionando.

## Validación

Ejecuta `node --test test/module-check.test.js test/requests.test.js` para comprobar el ejemplo, el comprobador y el contrato de referencia. Para ampliar las pruebas de tu implementación, adapta una copia del módulo de prueba a tu servicio de desarrollo y usa sus identificadores. El archivo [test/administration.test.js](../test/administration.test.js) cubre el registro dinámico en Rust. El [adaptador de Rust](../core-rust/src/catalog/remote.rs) muestra la normalización de las respuestas.

## Catálogos de conexiones · DuoMusic 1.11

La [guía interactiva](https://duomusic.net/desarrolladores#modulos) muestra el manifiesto, los campos de cada ruta y las respuestas. El [catálogo de ejemplo](../examples/module/repository.json) apunta al servicio de prueba del puerto 4000.

1. Arranca el servicio del ejemplo. Comprueba el manifiesto con la clave del módulo.
2. En la configuración del nodo, permite `http://127.0.0.1:4000` en `ADDON_ORIGINS`. Conserva los demás orígenes que ya uses. Para un equipo diferente usa HTTPS.
3. Copia el catálogo en una ruta que pueda leer el usuario del nodo y que solo pueda modificar el operador. Para Linux, un ejemplo es `DUOMUSIC_PLUGIN_CATALOGS=/etc/duomusic-node/catalogos/estudio.json`. Las rutas adicionales se separan con dos puntos.
4. Reinicia el nodo al cambiar el entorno. En **Gestionar → Complementos**, revisa el repositorio, el origen y los permisos. Introduce el token en la primera instalación. **Comprobar conexión** vuelve a leer las capacidades del servicio instalado.
5. Para publicar una revisión del descriptor, actualiza el archivo y pulsa **Buscar actualizaciones**. El núcleo compara las capacidades y la revisión de inventario. Si cambian los permisos del servicio su conexión deja de estar disponible hasta una aprobación compatible. No se descargan ni ejecutan binarios de terceros.

### Repositorios firmados

Cada clave de confianza de `DUOMUSIC_PLUGIN_KEYS` es una clave pública Ed25519 de 32 bytes en base64url sin relleno. Separa varias con comas. Al configurar una clave se rechazan todos los archivos sin firma. El documento firmado solo contiene `payload` y `signature`, en base64url sin relleno. Firma los bytes UTF-8 exactos del JSON, antes de codificarlos. Distribuye las claves públicas por un canal de confianza. No reutilices la clave de firma de los instaladores.

En el equipo de publicación, con una clave Ed25519 propia y OpenSSL compatible, puedes generar el sobre de esta forma. La clave privada permanece fuera del repositorio y del servidor.

```sh
python3 examples/module/sign-catalog.py --key "$HOME/.config/duomusic/catalogo.pem" \
  --input examples/module/repository.json --out /ruta/nueva/estudio-firmado.json
```

Un identificador ya instalado no se reasigna a otro origen. El número de versión identifica el descriptor de la conexión y es independiente de `apiVersion`. El token del módulo se configura por separado. El nodo oculta los catálogos con formato o firma incorrectos e informa del número de incidencias.

### Estado de una canción

En el detalle o en una búsqueda puedes añadir `audioStatus` con `available`, `preparing` o `unavailable`. Indica `explicit: true` para una pista marcada como explícita. Si tienes etiquetas de normalización, añade `replayGainDb` entre −40 y 20 y `replayPeak` entre 0,00001 y 32. Los clientes anteriores pueden ignorar estos campos. La autorización del audio sigue dependiendo del servidor y de que el servicio responda en su ruta de audio.

## SDK y operaciones opcionales de DuoMusic 1.13

El [SDK de Node.js](../sdk/node/README.md) no necesita dependencias de ejecución externas. El [ejemplo Estudio](../examples/studio/server.js) genera cuatro notas estéreo, letra LRC y traducción, e implementa las cinco operaciones nuevas. La guía pública está en [Desarrolladores](https://duomusic.net/desarrolladores#sdk).

El manifiesto de `GET /module/v1/` sigue usando `apiVersion: 1`. Los cinco booleanos originales se mantienen. `download` y las opciones de la tabla son facultativos. Solo deben ser `true` cuando el módulo implementa la operación. Las extensiones deben autorizarse además en **Gestionar → Solicitudes** para ese origen. En conexiones instaladas desde un repositorio, un cambio de capacidades exige una actualización aprobada por el propietario.

| Permiso | Solicitud al módulo | Resultado |
| --- | --- | --- |
| `metadata` | `GET /module/v1/metadata/tracks/{id}` | Referencia con título y, si están disponibles, créditos, género, sello y biografía. |
| `translation` | `GET /module/v1/lyrics/{id}/translation?language=en` | `{"lyrics":"…"}` con tiempos compatibles con la letra original. |
| `recommendations` | `GET /module/v1/recommendations?seed=t_001&limit=40` | `tracks` en formato de catálogo del módulo. |
| `imports` | `POST /module/v1/imports` | Recibe `provider` e `id`, devuelve `name` y una lista de referencias `tracks`. |
| `requests` | `POST /module/v1/requests` y `GET /module/v1/requests/{uuid}` | Mismo `id` y `status` con `processing`, `ready` o `rejected`. Añade `trackId` o `albumId` al terminar. |

Los módulos antiguos pueden seguir usando el manifiesto original. En la búsqueda, devolver `isrc`, `artistMbid`, `recordingId`, `releaseId` y `externalIds` válidos mejora la selección de ediciones sin cambiar el identificador local. Los identificadores externos admitidos son `deezer`, `spotify` y `appleMusic`. Los datos se validan en el núcleo.

El [contrato OpenAPI](module-openapi.json) detalla los campos. La [guía de comunidad](https://web.duomusic.net/comunidad) explica el recorrido del oyente y del administrador.
