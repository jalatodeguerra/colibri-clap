# colibri-clap

Write [CLAP](https://cleveraudio.org/) audio plugins in [Colibri](https://github.com/jalatodeguerra/Colibri): the plugin's description, parameters, state and its DSP, with no Rust written per plugin.

Status: milestone 1. `examples/gain`, written only in Colibri, builds into a `gain.clap` on Linux and passes [clap-validator](https://github.com/free-audio/clap-validator) 0.4.1 (32 passed, 0 failed, 1 warning, 11 skipped: see [Validating](#validating)).

## What is here

| | |
|---|---|
| `packages/clap/` | the Colibri package a plugin imports (`import clap`): the `Plugin` and `Processor` interfaces, the host classes (`AudioIO`, `Events`, `Link`, ...), test helpers. Its native half is `packages/clap/native` |
| `crates/colibri-clap-host/` | the Rust layer of a plugin: the CLAP entry (on [clack](https://github.com/prokopyl/clack)), the main-thread Vm, the audio processor that calls the compiled `@realtime` code, the `entry!()` macro |
| `crates/colibri-clap/` | the `colibri-clap` tool: `colibri-clap build` |
| `examples/gain/` | a stereo gain with one parameter, in Colibri only |
| `examples/gesture/` | a plugin that answers parameter changes through the parameter output (values and gestures) and faults on purpose: it tests the shims and the fault path through compiled code |
| `examples/probe/` | a plugin that tests the host layer: two processor classes (the one `make` returns must be called) and a `reset` the first block depends on |
| `scripts/validate.sh` | builds clap-validator 0.4.1 and runs it on a plugin |

The audio code of a plugin (`@realtime process`) is compiled ahead of time by `colibri build-rt` into an object that is linked into the plugin library; everything that is not on the audio thread (description, parameter text, state, `make`) runs in a Colibri Vm on the main thread. The design is in the Colibri repository's real-time design (the `clap` package, section 9).

## Building the gain example (Linux)

You need Rust (stable), and a `colibri` built with the `aot` feature from the revision in `colibri-rev.txt`:

```sh
cargo install --git https://github.com/jalatodeguerra/Colibri \
    --rev "$(cat colibri-rev.txt)" colibri-lang --features aot --locked
```

then

```sh
cargo run -p colibri-clap -- build examples/gain -o target/gain.clap
```

(`--colibri PATH` or `$COLIBRI` names a `colibri` that is not on the `PATH`.) The build compiles the audio code, builds a small cdylib around it (about a minute the first time; `--target-dir` shares the cargo target between plugins), checks it (the object has no undefined symbols, the library exports only `clap_entry`, panics unwind) and appends the program: the result is one `gain.clap`.

Anything after `--` goes to `colibri build-rt` (the loop budget options, for instance). The channel loops of a plugin count at most 64 iterations: the build passes `--budget-unknown-trip 64` unless you give your own.

## Testing

```sh
colibri test packages/clap      # the package's own tests, in the interpreter
colibri test examples/gain      # the examples' tests, in the interpreter
colibri test examples/gesture
colibri test examples/probe
cargo test --workspace          # the crates; with COLIBRI set (and on Linux) it also builds
                                # the examples, loads them, runs audio through the compiled code
                                # and checks the audio thread allocates nothing
```

The allocation check is real: the tests build the plugins with the hidden option `--alloc-audit`, which puts a counting allocator inside the plugin library (cargo feature `alloc-audit` of `colibri-clap-host`, armed on the audio thread around `process` and `reset`) and lets the test host read the count through a private CLAP extension. A counter in the test host cannot see the plugin's allocations: the library has an allocator of its own.

A block that faults never returns an error to the host (clack would log it on the audio thread): the outputs are silent and marked constant, the status is `Sleep`, and the fault is logged once on the main thread.

## Validating

```sh
COLIBRI=/path/to/colibri scripts/validate.sh            # builds gain.clap, then validates it
scripts/validate.sh path/to/plugin.clap                 # validates another plugin
```

clap-validator 0.4.1 has no release binary, so the script clones its `0.4.1` tag, checks the commit, and builds it in `target/clap-validator` (`$VALIDATOR_DIR` changes the place).

Result for `examples/gain`: 44 tests run, 32 passed, 0 failed, 1 warning, 11 skipped. The skipped ones are for what the plugin does not have (note ports, 64-bit audio, the preset discovery factory, audio-ports-config and the other layout extensions). The warning is `process-audio-denormals`: the plugin sets flush-to-zero and denormals-are-zero around every call, and the warning is the same for an empty Rust plugin: the test's own generation of denormal input is what takes the time.

## Colibri revision

Every Colibri crate this repository uses is pinned to the commit in `colibri-rev.txt` (and the same commit in `Cargo.toml`), and CI builds `colibri` from it: a plugin's compiled object is only activated by the runtime of the `colibri` that built it. To move to a newer Colibri, change both together.

## License

MIT
