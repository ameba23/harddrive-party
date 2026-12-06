## WIP

- Start harddrive-party from the repository root with `cargo run -- start --share-dir <PATH>`.
- Run `trunk serve --features dev` from `web-ui/`.
- Open the browser at `http://localhost:8080`

The `dev` feature makes the frontend talk to the harddrive-party UI server at `http://127.0.0.1:3030`. Without `dev`, the frontend uses the browser page origin, which is the mode used when the built assets are embedded and served by the main binary.

To rebuild the embedded UI assets, run `./build-ui.sh` from the repository root.

## Mock UI mode

- Run `trunk serve --features mock-ui` from `web-ui/`.
- Enable mock mode in the browser: `http://localhost:8080/?mock=1`
- Select scenario: `http://localhost:8080/?mock=1&scenario=slow`

Available scenarios:
- `default`
- `slow`
- `bursty`
- `large-index`
- `errory`

## Frontend tests

- From the repository root, enter the project dev shell with `nix develop` to make Firefox, `geckodriver`, and the matching `wasm-bindgen-test-runner` available.
- Run `cargo test --locked --manifest-path web-ui/Cargo.toml --target wasm32-unknown-unknown --lib`.

These tests use `wasm-bindgen-test` and run headless in Firefox via the Cargo runner configured in the repo.

The `Try find \`webdriver.json\` ... Not found` line in the test output is expected. `webdriver.json` is optional and is only needed if custom WebDriver capabilities are required.

## CI

A CI job needs:
- the `wasm32-unknown-unknown` Rust target
- `wasm-bindgen-test-runner` matching the `wasm-bindgen` version in `web-ui/Cargo.lock`
- Firefox
- `geckodriver`

CI runs the same test command from the repository root.
