# Working on netwatcher

netwatcher is a Rust program that watches a computer's Wi-Fi, works out what is at fault when it breaks, and repairs it. Start with [README.md](README.md) and [docs/how-it-decides.md](docs/how-it-decides.md).

## Commands

```sh
cargo build
cargo test                      # unit tests and simulation tests
cargo test --test scenarios     # simulation tests only
cargo fmt --check
cargo clippy --all-targets
```

The simulation tests use virtual time and need no root and no Wi-Fi card. `netwatcher run` and `netwatcher install` change the real Wi-Fi. Do not run them to test a change unless you mean to.

Rust 1.89 is the oldest supported version. `status`, `diagnose` and `help` are safe to run: they change nothing.

## Layout

| Path | What it holds |
|---|---|
| `src/engine/` | Every decision. No OS code. |
| `src/platform.rs` | The traits between the engine and the OS: `Wifi`, `Net`, `Card`, `SpeedTest`. |
| `src/types.rs` | Shared types, and `Caps`: what a Wi-Fi stack can do. |
| `src/config.rs` | `SETTINGS`, the one table of settings, defaults and meanings. |
| `src/db.rs`, `src/state.rs` | Failed radios, and other state that survives a restart. |
| `src/logger.rs`, `src/clock.rs`, `src/command.rs` | The log, time, and running outside programs. |
| `src/linux/`, `src/macos/`, `src/windows/` | The traits for each OS. |
| `src/unix_icmp.rs`, `src/macos_util.rs`, `src/windows_util.rs` | Ping for Linux and macOS, and OS helpers whose tests run everywhere. |
| `src/speedtest.rs` | The speed test. |
| `src/service/`, `src/cli.rs` | Service install, and the command line. |
| `tests/sim/`, `tests/scenarios.rs` | The fake world, and the scenarios that run the real engine in it. |
| `lab/` | Tests of the real program against real Wi-Fi software with simulated radios (Linux, root). See [lab/README.md](lab/README.md). |
| `.cargo/config.toml` | Link options for Windows. A `RUSTFLAGS` environment variable switches them off. |
| `docs/` | User documentation. |

## Rules

- **Capabilities, not OS checks.** The engine never asks which OS or Wi-Fi stack it runs on. It reads `Caps`. A stack that cannot do something turns the capability off and gives a reason. Never let the engine call a method whose capability is off. The fake world panics on some of these.
- **Log wording is an interface.** Tests assert on it and people search for it. Do not reword a sentence without a reason. If you do, update the tests, `lab/lab-tests.sh`, `docs/how-it-decides.md` and `docs/sample-log.txt`.
- **Every rule has a scenario.** Add or change one in `tests/scenarios.rs` with any change in behavior. All time in the engine goes through the `Clock` trait, so tests stay fast and repeatable.
- **Wall time for what is stored, monotonic time for intervals.** Clocks jump and machines sleep.
- **No shell.** Run outside programs through `src/command.rs` with separate arguments. Treat network names, kernel log text and command output as untrusted.
- **Blame carefully.** If a fault could lie elsewhere, do not blame the radio. A card reset is the last step and must never loop.
- **Settings live in one table.** A new setting goes in `SETTINGS` and in `docs/configuration.md`. Do not change existing names or defaults lightly.
- **No personal data.** Never commit real network names, hardware addresses, host names, user paths or field logs. Use the lab names in `tests/sim/mod.rs` and addresses that start with `02:`.
- **Be honest in the docs.** Do not say something works on real hardware until someone has tested it. Tick it in `docs/manual-test-checklist.md` first.

## Style

- Start each file with a comment on its purpose. Document each function with its inputs and outputs. Explain why, not what.
- Prefer early returns. Handle errors openly; do not swallow them.
- Write docs in plain, short sentences.
- Write commit messages in the imperative mood ("Add feature").

## Sample log

`docs/sample-log.txt` is real engine output, not written by hand. To make it again, run `TZ=UTC cargo test sample_log -- --ignored`.
