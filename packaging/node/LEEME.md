# DuoMusic Server para Linux

Este paquete instala el servidor de música, la API y el asistente de consola. Necesitas Linux x86-64 o ARM64 con systemd, Python 3.11 o posterior, FFmpeg, FFprobe, certificados de confianza y OpenSSL 3 o posterior.

## Instalar

Descarga el archivo correspondiente a tu arquitectura en [Releases](https://github.com/DuoMusicNet/server/releases) y verifica su huella contra las publicadas para esa versión. Extrae el paquete, entra en su directorio y comprueba el contenido antes de instalar.

```sh
sha256sum -c SHA256SUMS
sudo bash instalar.sh
```

Una instalación nueva se ejecuta con el usuario de servicio `duomusic-node` y escucha en `127.0.0.1:3000`. El asistente crea el administrador de música, que tiene una contraseña independiente de la cuenta general. Si cierras el instalador puedes abrir el asistente con `sudo duomusic`.

| Comando | Resultado |
| --- | --- |
| `sudo duomusic local` | Crear el administrador local o comprobar el acceso |
| `sudo duomusic estado` | Consultar la instalación y la dirección de la API |
| `sudo duomusic nombre "Casa"` | Renombrar el nodo |
| `sudo duomusic bibliotecas` | Consultar las fuentes disponibles |
| `sudo duomusic crear-biblioteca "Conciertos"` | Crear una carpeta dentro del espacio gestionado |
| `sudo duomusic escanear` | Volver a leer los archivos de música |
| `sudo duomusic usuarios` | Ver usuarios locales y sus roles |
| `sudo duomusic clave` | Restablecer la contraseña de un administrador local |
| `sudo duomusic vincular` | Asociar el nodo con una cuenta de DuoMusic |

En un equipo con otra herramienta llamada `duomusic` se conserva ese comando. En ese caso usa `sudo /opt/duomusic-node/current/duomusic`.

## Uso autónomo

1. Ejecuta `sudo duomusic local`. Añade música a `/srv/duomusic-node/music` y concede lectura al usuario de servicio. Las bibliotecas adicionales gestionadas se encuentran en `/srv/duomusic-node/libraries`.
2. Prueba `curl -fsS http://127.0.0.1:3000/health` y `curl -fsS http://127.0.0.1:3000/api/v1` en el equipo de música.
3. Para acceder desde otros dispositivos configura un origen HTTPS con certificado válido, reenvío de WebSocket y rangos de audio. Configura `PUBLIC_URL` con ese origen en `/etc/duomusic-node/node.env` y ejecuta `sudo systemctl restart duomusic-node` en una pausa. Elige la dirección HTTPS del nodo en la aplicación.
4. Si necesitas gestionar usuarios directamente desde Linux, usa el subcomando `user` como usuario de servicio. El directorio de datos de una instalación estándar es `/var/lib/duomusic-node`.

```sh
sudo -u duomusic-node env DATA_DIR=/var/lib/duomusic-node \
  /opt/duomusic-node/current/duomusic-core user list
```

El servidor expone la API local de administración en `/api/v1/admin/` para sesiones de administrador. Consulta [el contrato del nodo](https://github.com/DuoMusicNet/server/blob/main/docs/openapi.json). Esta distribución funciona sin panel HTML.

## Uso con una cuenta

Elige `sudo duomusic vincular`, abre el enlace temporal que imprime la consola y aprueba el vínculo desde la cuenta correcta. Comprueba el nombre de usuario antes de confirmar en la terminal. La activación de la pasarela es opcional. En el reproductor, el transporte indirecto requiere una elección explícita. Los archivos musicales siguen en tu equipo.

Consulta `/etc/duomusic-node/node.env` para los orígenes, bibliotecas y el conector directo. UPnP, HTTPS directo y el acuerdo ACME quedan desactivados de forma predeterminada. Abre únicamente los puertos necesarios para tu instalación.

## Actualización

El paquete incluye la clave **pública** de verificación del canal oficial. Las copias compiladas por terceros pueden tener otro origen. Comprueba la procedencia antes de instalar. Para las versiones oficiales disponibles en el canal firmado, el propietario local puede habilitar `sudo duomusic actualizaciones` o volver a `sudo duomusic manual`. Cada actualización desde la plataforma exige confirmar la versión concreta. El código de GitHub y el canal de actualizaciones firmadas se distribuyen por separado.

Guarda una copia de la configuración, los datos y la música antes de cambiar de versión. Las instalaciones antiguas que usen una interfaz web integrada deben revisar este cambio de distribución antes de actualizarse.
