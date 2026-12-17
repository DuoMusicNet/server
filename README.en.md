# DuoMusic Server

[Español](README.md) · [Clients](https://github.com/DuoMusicNet/clients) · [HTTP API](docs/openapi.json) · [Build a module](docs/MODULES.md)

Self-host your music in Rust. Index local folders, serve audio ranges, organize playlists, use Connect, host a Jam and manage local permissions. This distribution provides an HTTP API and command-line administration. The hosted account service and web application are independent. Local login works without a DuoMusic account.

## Run locally

Install Rust 1.98, a C compiler, FFmpeg and FFprobe on Linux or macOS. Run these commands in Bash from the repository root.

```bash
cargo build --manifest-path core-rust/Cargo.toml --locked --release
export DATA_DIR="$HOME/.local/share/duomusic-test" MUSIC_DIR="$PWD/music"
export CORE_LISTEN=127.0.0.1:3000 PUBLIC_URL=http://127.0.0.1:3000
mkdir -p "$MUSIC_DIR"
bin=core-rust/target/release/duomusic-core
read -r -s -p 'Local admin password (at least 8 characters) ' password
printf '\n'
printf '%s\n' "$password" | "$bin" user add admin --admin --password-stdin
unset password
"$bin"
```

Check `http://127.0.0.1:3000/health` and `http://127.0.0.1:3000/api/v1` from a second terminal. Configure an HTTPS origin for access from other devices. The [Linux installer](packaging/node/LEEME.md) adds a systemd unit and an interactive wizard.

To build the container use `docker build --target node -t duomusic-server .`. Mount your music read-only at `/music` and keep a persistent volume at `/data`. The server image runs as UID 10001. The main [README](README.md) includes an example.

The [optional SDK](sdk/node/README.md) and integration tests use Node.js 22.13 or later. Music playback and local indexing run without a JavaScript runtime. See the [contribution guide](CONTRIBUTING.md) and [MIT license](LICENSE).
