# Cómo contribuir a DuoMusic Server

Empieza con un cambio pequeño y una prueba que muestre qué aporta. Para el protocolo v1 verifica también clientes de una versión anterior. Si introduces una capacidad, anuncia su disponibilidad y define el comportamiento para los clientes que todavía no la entienden.

## Validación local

En Linux o macOS instala Rust 1.98 con Rustfmt y Clippy, herramientas para compilar C, FFmpeg, FFprobe, Python 3.11 o posterior, OpenSSL 3 o posterior y Node.js 22.13 o posterior para las pruebas.

```sh
cd core-rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --release
cd ..
npm ci --ignore-scripts
npm test
export RUST_CORE_BIN="$PWD/core-rust/target/release/duomusic-core"
python3 -m unittest discover -s packaging/node/tests -p '*test.py'
```

Si usas `CARGO_TARGET_DIR` cambia la ruta de `RUST_CORE_BIN`. Las pruebas arrancan procesos de corta duración sobre bucle local, con cuentas desechables y música generada. El asistente omite los dos casos opcionales que verifican los servicios del operador cuando estos no están disponibles. El modo autónomo tiene sus propias pruebas.

Puedes ejecutar `npm run test:sdk` para probar los módulos de muestra. Para ensayar el ciclo de un disco retirado, ejecuta `node --test test/optional/resource-alerts.test.js` con `RUST_CORE_BIN` definido.

## Publicación

- Mantén los ejemplos en dominios reservados para pruebas. Los secretos se generan al ejecutar las pruebas y quedan fuera de Git.
- Evita introducir credenciales de firma, cuentas reales, música de usuarios, binarios de distribución o registros privados.
- Los cambios en `core-rust/protocol` afectan al servidor y a los consumidores del protocolo. Conserva los casos que comprueban qué rutas se pueden reenviar.
- Los módulos tienen permisos explícitos. Las búsquedas y el acceso al audio deben respetar las bibliotecas autorizadas.

Al abrir una incidencia, incluye versión, sistema operativo, resultado esperado y pasos reproducibles con una pista sintética.
