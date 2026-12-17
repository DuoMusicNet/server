# Crear un paquete Linux

Desde la raíz del repositorio usa Docker Buildx y Python 3.11 o posterior. El objetivo `native-output` produce un ELF estático, su descriptor y avisos de licencia. El objetivo `node` crea la imagen ejecutable.

```sh
arch=amd64
docker buildx build --platform "linux/$arch" --target native-output \
  --output "type=local,dest=dist/$arch" .
python3 packaging/node/build.py --arch "$arch" \
  --binary "dist/$arch/duomusic-core" \
  --info "dist/$arch/build.json" \
  --licenses "dist/$arch/licenses" --out dist/releases
```

Cambia `amd64` por `arm64` para generar el otro instalador. Usa un equipo de la arquitectura seleccionada o un entorno con emulación. La compilación ejecuta `duomusic-core --capabilities` en la propia imagen para evitar que se mezclen descriptores.

La herramienta exige un ejecutable del servicio de música, un catálogo Rust y la modalidad API sin interfaz de administración. Contrasta el identificador de compilación, la arquitectura y las licencias. Rechaza material privado conocido. Revisa siempre el árbol de salida antes de publicar.

Para crear el ZIP del SDK ejecuta `python3 scripts/package-sdk.py dist/DuoMusic-SDK-Node.zip`. El ZIP incluye el ejemplo, la definición OpenAPI, las declaraciones TypeScript y la licencia.

## Versiones

Un cambio en `main` inicia las pruebas de integración. Una etiqueta `vX.Y.Z` que corresponda a la versión de Cargo y a los contratos del servidor genera los dos instaladores y el ZIP del SDK. El flujo de publicación compara las huellas SHA-256 antes de crear la versión en GitHub. Las etiquetas se crean de forma explícita.

La clave pública de la plantilla se usa exclusivamente para verificar versiones del canal firmado oficial. Las publicaciones de GitHub no habilitan instalaciones automáticas, no modifican el canal oficial y no tienen acceso a una clave privada de firma. Una distribución independiente debe usar su propia política de publicación.

El funcionamiento del instalador se explica en [la guía Linux](LEEME.md).
