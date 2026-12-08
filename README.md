# beichen-anvilcolors

Independent Rust/WASM anvil formatting plugin for BeichenMC with `/anvilcolors`-compatible permissions and YAML config (`&` and hex color formatting for anvil renames).

Target runtime: **BeichenMC `v0.3.0-mc26.4`** (`beichenmc:plugin` WIT / `wasm32-wasip2`).

## Build

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
```

Output component: `target/wasm32-wasip2/release/anvilcolors.wasm`

## Interoperability Notice

This is an independent Rust implementation built for BeichenMC. No upstream source code is copied or bundled. It is not affiliated with or endorsed by upstream anvil-color plugin projects or their authors.

## License

MIT License (see `LICENSE`).
