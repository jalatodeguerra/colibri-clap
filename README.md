# colibri-clap

Write [CLAP](https://cleveraudio.org/) audio plugins in [Colibri](https://github.com/jalatodeguerra/Colibri): the plugin's description, parameters, state and its DSP, with no Rust written per plugin.

Status: milestone 2. `examples/gain` (an effect) and `examples/synth` (an eight-voice instrument with note input), written only in Colibri, build into `.clap` files on Linux and pass [clap-validator](https://github.com/free-audio/clap-validator) 0.4.1 (gain: 32 passed, 0 failed, 1 warning, 11 skipped; synth: 36 passed, 0 failed, 0 warnings, 8 skipped, the note tests among them: see [Validating](#validating)).

## What is here

| | |
|---|---|
| `packages/clap/` | the Colibri package a plugin imports (`import clap`): the `Plugin` and `Processor` interfaces, the host classes (`AudioIO`, `Events`, `Link`, ...), test helpers. Its native half is `packages/clap/native` |
| `crates/colibri-clap-host/` | the Rust layer of a plugin: the CLAP entry (on [clack](https://github.com/prokopyl/clack)), the main-thread Vm, the audio processor that calls the compiled `@realtime` code, the `entry!()` macro |
| `crates/colibri-clap/` | the `colibri-clap` tool: `colibri-clap build` |
| `examples/gain/` | a stereo gain with one parameter, in Colibri only |
| `examples/synth/` | an eight-voice synth (sine or saw, attack and release) with a note input port, sample-accurate notes and parameter events |
| `examples/wavetable/` | a plugin that tests what the main thread shares with the audio code through the `Link`: a wavetable published through a `BufferSlot`, values sent through a `Ring`, the host's timer, `split_blocks_at_params` |
| `examples/gesture/` | a plugin that answers parameter changes through the parameter output (values and gestures) and faults on purpose: it tests the shims and the fault path through compiled code |
| `examples/probe/` | a plugin that tests the host layer: two processor classes (the one `make` returns must be called) and a `reset` the first block depends on |
| `scripts/validate.sh` | builds clap-validator 0.4.1 and runs it on a plugin |

The audio code of a plugin (`@realtime process`) is compiled ahead of time by `colibri build-rt` into an object that is linked into the plugin library; everything that is not on the audio thread (description, parameter text, state, `make`) runs in a Colibri Vm on the main thread. The design is in the Colibri repository's real-time design (the `clap` package, section 9).

## What a plugin can use (besides gain's parameters)

* **Notes.** `Plugin.ports()` returns `clap.Ports { sidechain: false, notes: true }` for one note input port. It takes CLAP note events and MIDI (CLAP preferred), and the Rust layer turns both into the kinds of `Events`: `NOTE_ON`, `NOTE_OFF` (a CLAP note off or choke, a MIDI note off, a MIDI note on with velocity 0), `CC`, `BEND`, `PRESSURE` (channel pressure, polyphonic key pressure and the CLAP pressure expression; `ev.key(i)` is the key, or -1 for the whole channel) and `PARAM`, with `key`, `channel`, `velocity`/`cc_value`/`bend`/`pressure` and `time(i)`, the frame. A note on for "any key" is dropped; a note off or choke for any key or channel (a host's "all notes off", or a note ended by its id alone) stays a `NOTE_OFF` with `ev.key(i) == -1` (every note of that channel) and `ev.channel(i) == -1` (every channel), which the synth handles by releasing every voice. An off that names only a note id (no key, no channel) is that same wildcard: the note id is not carried yet, so it releases every voice, not the one note. Indexing an array by `ev.key(i)` or `ev.channel(i)` of a `NOTE_OFF` faults when it is -1, so check for -1 first. Note-end events and MIDI out are not there yet. `examples/synth` handles events at their frame: it renders up to the next event, applies it and goes on.
* **Parameters, sample-accurately.** `params.get(id)` is the value at the start of the block; the `PARAM` events of the block carry the changes at their frames. A plugin that wants the host layer to do the cutting overrides `Plugin.split_blocks_at_params` to return a number of frames (`clap.DEFAULT_MIN_CHUNK` is 32): `process` is then called for parts of the block, cut at parameter events, none shorter than that (an event nearer than that to the start or end of the block, or to the previous cut, stays inside its part and is delivered at its frame), and `params.get(id)` is the value at the part's start. It is off by default (0): every part is a call.
* **The main thread and the audio code.** The `Link` makes the channels, in `on_main` and in the processor's constructor `make` (both get the same `Link`):
  * **Rings.** The processor's constructor takes its end with `link.ring_float(name, capacity, end)` (`ring_int`, `ring_bool`): the core `Ring[T]` of that name, kept in a field; `end` is `clap.PRODUCER` or `clap.CONSUMER`, the end the processor holds. The main thread takes the other end with `link.producer_float(name, capacity)` or `link.consumer_float(name, capacity)` (`_int`, `_bool`), which is a host-class handle (`clap.ProducerFloat`, `clap.ConsumerFloat`, ...) that does only that end's work: `try_push_from` for a producer, `try_pop_or` for a consumer, and `len` and `capacity`. The link refuses the same end on both sides, an end taken twice by one side, another capacity or type, the main call inside `make` and the processor's call outside it, and a processor end with no main-thread end (an error when the plugin is activated).
  * **Buffer slots.** `link.slot_f32(name)` (`slot_f64`, `slot_i32`, `slot_i64`, `slot_u8`) gives the processor, in `make`, the core `BufferSlot[T]`: it reads `current()` and `swapped()`. The main thread gets `link.slot_writer_f32(name)` (`slot_writer_float`, `_i32`, `_int`, `_u8`): a `clap.SlotWriterF32` that can `publish(List[f32])` (the list is copied) and `collect()`, and cannot latch or read. The host latches every slot of the activated graph (the core's `Activation::latch_slots`: the ones the processor made itself too) once per host block, before the compiled code, and collects the buffers it gave back on the timer, after a `tick`, in the main-thread callback and when the plugin is deactivated.
  * **Why the main thread never holds a `Ring` or a `BufferSlot`.** Compiled code takes no per-end lock, and the core refuses `latch` only in `@realtime` code, so a `latch` or a `pop` run by the main thread on a handle the processor also uses would race the audio thread (free the buffer the audio code is reading, tear a ring element). The main-side handles are host classes with one end's operations; a processor cannot hold one either (the checker refuses a host object in a processor's fields, and the activation walk refuses one in the graph). A plugin that keeps a copy of the processor's own handle outside it (a module global set in `make`) gets nothing from it: while the processor is active the core holds the audio side of every `BufferSlot` of its graph, and the host holds the processor's end of every ring the link made (`Ring::hold_end`), until the activation ends, so `latch`, `current`, `swapped` and the processor's end of the ring (`try_pop_or`, `try_push_from`) fail "in use" on the main thread. `examples/stash` is the test of that.
  * `link.start_timer(ms)`: `Plugin.tick` runs on the main thread at that period, through the CLAP timer-support extension (a host without it never calls `tick`). A plugin with a slot gets a 100 ms timer for the collecting if it asks for none; a `start_timer` after that registers the timer again with the period it asked for, and a failing `tick` is logged once per activation.
  * Tests in the interpreter: `clap.test_make(link, make, cfg)` calls `make` as the host does (the ends it asks for are the processor's) and `clap.test_latch(link)` does what the host does before a block. They work on a `clap.test_link(n)` only: the link of a running plugin refuses them (a `latch` from plugin code on the main thread would free a buffer the audio thread reads).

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
colibri test examples/synth
colibri test examples/wavetable
cargo test --workspace          # the crates; with COLIBRI set (and on Linux) it also builds
                                # the examples, loads them, runs audio through the compiled code
                                # and checks the audio thread allocates nothing
```

The allocation check is real: the tests build the plugins with the hidden option `--alloc-audit`, which puts a counting allocator inside the plugin library (cargo feature `alloc-audit` of `colibri-clap-host`, armed on the audio thread around `process` and `reset`) and lets the test host read the count through a private CLAP extension. A counter in the test host cannot see the plugin's allocations: the library has an allocator of its own.

A block that faults never returns an error to the host (clack would log it on the audio thread): the outputs are silent and marked constant, the status is `Sleep`, and the fault is logged once on the main thread.

## Validating

```sh
COLIBRI=/path/to/colibri scripts/validate.sh            # builds gain.clap, then validates it
scripts/validate.sh path/to/plugin.clap                 # validates another plugin (target/synth.clap, say,
                                                        # after `colibri-clap build examples/synth -o target/synth.clap`)
```

clap-validator 0.4.1 has no release binary, so the script clones its `0.4.1` tag, checks the commit, and builds it in `target/clap-validator` (`$VALIDATOR_DIR` changes the place).

Result for `examples/synth`: 44 tests run, 36 passed, 0 failed, 0 warnings, 8 skipped (what the plugin does not have: 64-bit audio, the preset discovery factory, audio-ports-config and the other layout extensions). The three note tests (`process-note-out-of-place-basic`, `-inconsistent`, `-wildcard`) run and pass.

Result for `examples/gain`: 44 tests run, 32 passed, 0 failed, 1 warning, 11 skipped. The skipped ones are for what the plugin does not have (note ports, which the synth has, 64-bit audio, the preset discovery factory, audio-ports-config and the other layout extensions). The warning is `process-audio-denormals`: the plugin sets flush-to-zero and denormals-are-zero around every call, and the warning is the same for an empty Rust plugin: the test's own generation of denormal input is what takes the time.

## Colibri revision

Every Colibri crate this repository uses is pinned to the commit in `colibri-rev.txt` (and the same commit in `Cargo.toml`), and CI builds `colibri` from it: a plugin's compiled object is only activated by the runtime of the `colibri` that built it. To move to a newer Colibri, change both together.

## License

MIT
