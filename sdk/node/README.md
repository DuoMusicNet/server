# SDK de módulos de DuoMusic para Node.js

Este SDK sirve para crear un servicio HTTP compatible con DoubleMusic y DuoMusic Server. Necesitas Node.js 22.13 o posterior para el complemento. El servidor de música y el directorio de cuentas funcionan en Rust.

## Primera prueba

Abre una terminal en la raíz del proyecto o del ZIP, donde están las carpetas `sdk` y `examples`. El ejemplo genera cuatro segundos de sonido estéreo en memoria. No hace peticiones a catálogos externos y no necesita instalar paquetes.

```sh
umask 077
mkdir -p secrets
test -s secrets/demo-module.token || openssl rand -hex 32 > secrets/demo-module.token
MODULE_TOKEN_FILE="$PWD/secrets/demo-module.token" node examples/studio/server.js
```

El servicio escucha en `127.0.0.1:4100`. Comprueba el manifiesto desde otra terminal en la misma carpeta.

```sh
printf 'Authorization: Bearer %s\n' "$(cat secrets/demo-module.token)" |
  curl -fsS --header @- http://127.0.0.1:4100/module/v1/
```

1. Si ambos procesos se ejecutan en el mismo equipo, añade `http://127.0.0.1:4100` a `ADDON_ORIGINS` del nodo conservando los orígenes anteriores. Con dos contenedores, usa una dirección alcanzable desde la red del nodo y adapta la interfaz de escucha del ejemplo.
2. Si has vinculado el servidor, en **Gestionar → Complementos** registra ese origen sin ruta y el token del archivo. Comprueba la conexión. Cada instancia necesita su propia clave.
3. En **Gestionar → Solicitudes**, activa las extensiones que quieras probar. Empieza con revisión manual. Para importar la lista sintética, elige el proveedor Spotify y el identificador `demo`. El ejemplo responde localmente.
4. Busca **Cuatro notas** de **Estudio DuoMusic**. Al reproducir, abre **Sonido y karaoke**, elige **Karaoke** y traduce al inglés. Consulta también los créditos en el menú de la canción.
5. Con el permiso `requests`, solicita **Cuatro notas** y permite entregar la referencia al complemento. El administrador puede enviarla al módulo. El ejemplo acepta esa referencia y rechaza los títulos que no genera.

La app web nunca solicita la clave del complemento a los oyentes. Para acceder desde otro equipo, despliega el servicio con HTTPS entre los dos extremos. No introduzcas el token en la URL, en un repositorio o en la ficha pública del catálogo.

## Escribir un módulo

Copia la carpeta `sdk/node`. Los tipos están en `index.d.ts`. Este ejemplo espera una clave privada en el entorno del proceso. Usa el archivo del ejemplo anterior si prefieres evitar variables con datos sensibles.

```js
const { createModule } = require('./sdk/node')
const track = { id: 't_azul', title: 'Azul', artist: 'Mar', duration: 180 }
const server = createModule({
  name: 'Mi catálogo',
  token: process.env.MODULE_TOKEN,
  handlers: {
    search: ({ q }) => ({
      tracks: ('Mar Azul'.toLowerCase().includes(q.toLowerCase()) ? [track] : [])
    }),
    detail: ({ kind, id }) => kind === 'tracks' && id === track.id ? track : null
  }
})
server.listen(4100, '127.0.0.1')
```

El SDK declara las capacidades a partir de los manejadores. Devuelve `null` si un elemento no existe. Cada manejador recibe `signal` para cancelar trabajo cuando el cliente se desconecta. Reserva los identificadores locales para el módulo y omite el prefijo del nodo. Se admiten entre 1 y 120 letras ASCII, números, guiones y guiones bajos.

| Función | Manejadores del SDK | Contrato |
| --- | --- | --- |
| Catálogo | `list`, `detail`, `featured` | Listas paginadas, detalles y destacados. `list` recibe `kind`, `limit`, `offset` y, en su caso, `artist`. |
| Buscador | `search` | Recibe `q`. Devuelve colecciones de hasta 200 resultados por tipo. |
| Audio e imagen | `audio`, `artwork` | Devuelve `{ type, data }` con un Buffer o `{ type, size, open }`. `open(inicio, finInclusivo)` entrega un Readable. El SDK responde a HEAD y rangos simples. |
| Audio protegido | `playback` | Opcional. Devuelve `{ drm:'clearkey', keys, manifest, info }`; el nodo entrega las claves y el manifiesto DASH al reproductor alojado. `null` equivale a `404` y al descriptor progresivo. |
| Descargas | `download: true` en la configuración | Requiere audio, permiso de la biblioteca y cliente autorizado. Desactivado por defecto. |
| Letras | `lyrics` | Texto TTML, LRC o sin tiempo. Mantén duraciones en segundos. |
| Créditos | `metadata` | Recibe `id` y responde con la ficha musical, título y créditos disponibles. |
| Traducciones | `translation` | Recibe `id` y `language`. Conserva los tiempos. Devuelve `{ lyrics }`. |
| Recomendaciones | `recommendations` | Recibe `seed` y `limit`. Devuelve `{ tracks }` con hasta 40 canciones. |
| Importación | `imports` | Recibe `provider` e `id` público. Devuelve `{ name, tracks }` con hasta 1000 referencias musicales. |
| Solicitudes | `submitRequest`, `requestStatus` | Requiere ambos. Responde con el UUID original, `status` y el identificador local cuando esté disponible. |

## Trabajos y reintentos

Guarda el UUID antes de iniciar el trabajo. Si se repite el POST, devuelve el estado actual. No crees una segunda tarea. Responde con `processing` hasta que el catálogo incluya la edición solicitada. Para `ready` devuelve `trackId` o `albumId`. Para una petición que no puedes atender usa `rejected`. Un cambio de permisos puede detener los siguientes envíos del nodo. Si tu servicio ya recibió la petición, gestiona la cancelación en el propio servicio.

El módulo recibe título, artista y metadatos de identificación. Añade ISRC o identificadores de MusicBrainz cuando los conozcas. No uses identificadores internos en esos campos.

Consulta [OpenAPI de módulos](../../docs/module-openapi.json) y el [ejemplo completo](../../examples/studio/server.js). En el repositorio de DuoMusic Server puedes probar el SDK con `node --test test/requests.test.js`. Define `RUST_CORE_BIN` para incluir la prueba con un nodo real.
