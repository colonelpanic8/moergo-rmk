default:
  @just --list

fmt:
  cargo fmt -p moergo-config -p moergo-config-wasm -p moergo-control -p xtask
  cargo fmt --manifest-path crates/glove80-rmk/Cargo.toml
  cargo fmt --manifest-path crates/go60-rmk/Cargo.toml
  cargo fmt --manifest-path crates/split-lighting-tests/Cargo.toml

check:
  cargo run --quiet -p xtask -- check

host-test:
  cargo test --workspace

board-check:
  cd crates/glove80-rmk && cargo check --bins
  cd crates/go60-rmk && cargo check --bins

split-lighting-test:
  cargo test --locked --manifest-path crates/split-lighting-tests/Cargo.toml

parity-check: check split-lighting-test board-check

firmware: dist

go60-firmware: go60-dist

firmware-all: firmware go60-firmware

go60-dist:
  cargo run --quiet -p xtask -- dist-go60

dist:
  cargo run --quiet -p xtask -- dist

inspect-uf2 file:
  cargo run --quiet -p xtask -- inspect-uf2 "{{file}}"
