# AGENTS.md

`nestor-satellite` is the Rust SDK for Nestor satellite drivers. This file is for coding agents:
read it before changing anything.

## Commands

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo clippy --all-targets -- -D warnings && cargo test   # without `voice`: no WebRTC
```

`lefthook.yml` runs the format check on the pushed files and the first clippy before each push
(`lefthook install` once). All must pass; CI runs them on stable Rust, checks that the default build has no webrtc, checks the
MSRV (1.95: Earshot needs it) and
runs `cargo audit` (also weekly; clean as of 31/10/2026, no ignored advisory: an advisory that cannot
be fixed goes in `.cargo/audit.toml` with its reason). Building needs a C compiler and `cmake` (libopus is bundled), and on Linux ALSA
headers for the `audio` feature (`libasound2-dev pkg-config`).

Features: none by default (pairing, the WebSocket link, intents, observations, text, tools, whose
arguments `jsonschema` checks); `voice` adds
WebRTC audio (`webrtc`, `rtc`, `opus`), the bundled voice and calls; `audio` adds cpal devices on top of
`voice`; `video` adds the camera on top of `voice` (`vp8-encoder` and `jpeg-encoder`, pure Rust,
`linuxvideo` on Linux); `wake` adds the detectors on top of `voice` (`sherpa-onnx`, whose build script
downloads its prebuilt static library from GitHub; its default keyword spotting model is fetched at
run time, checked against its pinned size and SHA-256 and unpacked with `bzip2` and `tar`, pure Rust,
words spelled with `unicode-normalization`; `earshot`, pure Rust); `cli` is the command, on
top of `audio`, `video` and `wake`. Nothing of `voice` may leak into the default build. Add dependencies with `cargo add`,
pin them to a full version, and commit `Cargo.lock`.

## Layout

```text
src/
├── protocol.rs   values of nestor.satellite/1: Device, Sdk, Capability, Manifest, PairingMethod, Behavior…
├── wire.rs       the JSON envelope: messages the satellite sends, strict decoding of what the core sends
├── codes.rs      enrollment codes (Crockford base32, normalised) and pairing URIs (nestor+http…)
├── pairing.rs    the pairing flow (device code, enrollment codes, refusals, Retry-After), Display, Voice,
│                 Enroller, TokenStore (file mode 600, same format as the Python SDK)
├── i18n.rs       Language: what is said to people, from the Fluent catalogue i18n/{en,fr}.ftl
├── client.rs     Satellite: builder (capabilities and pairing methods derived from what it is given),
│                 the WebSocket link (hello/welcome, acks, close codes, silence), Observer, Backoff
├── dispatch.rs   Dispatcher: one link message → Body or TextDisplay call + ack (transport-agnostic)
├── body.rs       Body: what a driver implements to carry out intents (no-op defaults), Use
├── engaged.rs    Engagement: what occupies the device (voice, conversation, call, live, snapshot,
│                 tool), told to Body::engaged as one set each time it changes
├── tools.rs      Tool, Risk, ToolSpec, Tools: the device's tools (device.tools), each call answered once
├── volume.rs     Volume: the speaker's level, a gain on all it plays, kept with the token; the built-in
│                 tool `volume` (feature `voice`)
├── text.rs       TextDisplay: where the assistant's words are shown (text.display)
├── update.rs     Updater: the driver's own software, reported and installed on request (device.update)
├── sessions.rs   MediaSessions: rules M1-M3, M5, M6 of media sessions (every build), VoiceHold, MediaIndicator
├── wake.rs       Gate: rules W1-W7 of waking, between the microphone and the audio (feature `voice`);
│                 WakeWord, WakeWordEngine and VoiceActivity ports, WakeEngines (registry by format)
├── words.rs      the household's wake word (W7): welcome.wake and intent.wake_word applied, the model
│                 fetched, checked and kept by digest, observation.wake_word (feature `voice`)
├── detectors.rs  KeywordEngine and KeywordWakeWord (sherpa-onnx keyword spotting, default model fetched
│                 once, KeywordTuning), EarshotVad (feature `wake`)
├── session.rs    the WebRTC connection of one session: VP8 video, a call both ways (feature `voice`)
├── camera.rs     Camera trait, Frame, TestPattern, V4l2Camera on Linux (feature `video`)
├── video.rs      CameraFeed (on only while used), VP8 and JPEG encoding (feature `video`)
├── voice.rs      WebRTC audio offered once welcomed, offered again while the link is up; Ice: the STUN and
│                 TURN servers the core last gave (R1) (feature `voice`)
├── voiceless.rs  `voice` without the feature: nothing to open, no device code said (keeps `cfg` out of the
│                 link and pairing)
├── audio.rs      AudioSource / AudioSink traits, SilenceSource / RecordingSink doubles, the one Reframer
│                 (20 ms frames) and Resampler (feature `voice`)
├── media.rs      Opus encode/decode, real-time pacing, WebRTC tracks (feature `voice`)
├── speech.rs     RecordedVoice: the device code and a few sentences said with the bundled clips (voice/),
│                 and the cues of intent.acknowledge, one per meaning (feature `voice`)
├── devices.rs    Microphone / Speaker through cpal (feature `audio`)
└── bin/nestor-satellite.rs   the CLI (feature `cli`): a speaker, or a text satellite in a terminal
schemas/          JSON Schemas copied from the server (do not edit by hand)
voice/            recorded clips of the spoken device code, copied from nestor-satellite-python
examples/         the drivers the README and the documentation show (led.rs, screen.rs), compiled by clippy
tests/            schemas, fake-core client tests (support/: the fake core, HTTP and WebSocket), conformance
```

## Rules

1. **Never depend on the server.** The server owns the protocol; this crate follows it. The server
   is only used by the conformance test, as the published `nestor-home` package (`.nestor-version`).
2. **Refreshing the schemas.** `schemas/` is a copy of the schemas of the `nestor-home` release in
   `.nestor-version`. The standard itself is https://nestorhome.dev/docs/satellites/protocol/ (rules N1,
   R1, P1-P8, I1-I3, L1-L5, T1-T4, U1-U3, A1-A4, M1-M7, W1-W7). To refresh:
   `uvx --from nestor-home=="$(cat .nestor-version)" nestor satellites schemas --out schemas/`, then adapt
   `protocol.rs`/`wire.rs` until `cargo test` passes. Every message the SDK sends is validated
   against these schemas, and the decoder must refuse what they refuse.
3. **Be lenient in what you read, strict in what you send.** An unknown message type from a newer
   core is ignored; a malformed known one is logged and dropped; constructors validate what is sent.
4. **The network loop never waits for the device.** `Body` methods return at once; a driver
   animates in its own task or thread. Physical safety lives in the driver, never in the link.
5. **Secrets:** the token is written with mode 600, never logged, and forgotten when the core
   refuses it (link closed with 4401, or 401 on an audio offer). An enrollment code is never logged
   either (`EnrollmentCode`'s `Debug` hides it); the device code is, always: it is how a headless
   device is paired.
6. **One link, audio apart.** Every message goes over the WebSocket link, never over WebRTC (no data
   channel). The voice is offered only when `welcome` allows `audio.capture` or `audio.playback` and
   says `voice` (A1), lives with the link, and pairing and the link never wait for it. 4409 (replaced) stops the satellite;
   1001, 4400 and a silent link (60 s) reconnect. The core is aiortc (Pipecat SmallWebRTC): keep
   the conformance run green.
7. **Pairing never fails silently.** Every refusal is logged; a refused enrollment code is never
   sent again; the device code takes over. Only `protocol_unsupported` and `invalid_request` stop
   the satellite (and, once paired, a link replaced with 4409). A pairing method is declared only when the driver gave what carries it out.
8. **People read sentences from the catalogue.** Anything shown, said or logged for people (codes,
   refusals, hints, errors) goes through `Language::say`/`describe`: add the sentence to both
   `src/i18n/en.ftl` and `fr.ftl` (a test checks they match), short, no em-dash. Logs for developers
   stay in English in the code.

9. **The bundled voice is the Python SDK's.** `voice/` is a byte-identical copy of
   `../nestor-satellite-python/src/nestor_satellite/voice/` (recorded by its `scripts/voice.py`,
   CC BY 4.0). Each piece of
   `pairing-code-spoken` between the digits has a clip: change that sentence only with new clips,
   then `cp -R ../nestor-satellite-python/src/nestor_satellite/voice/* voice/` and list new files in
   `speech.rs` (`core-unreachable-spoken` is said whole, from one clip). `heard.wav`, `done.wav` and
   `failed.wav` (the cues of `intent.acknowledge`, CC0) are sounds keyed by their meaning, the same in
   every language (`sounds` in `index.json`). It needs the `voice` feature, and is declared (`device_code.speech`) only for a
   sink given (not `test_audio`) and no display nor driver `Voice`; it stops when pairing ends,
   however it ends.
10. **Refused enrollment codes outlive the process.** The `TokenStore` file keeps their SHA-256
   (`refused`), even when the token is forgotten; a code is never written or logged in clear.
11. **No QR code.** This SDK films with a camera but reads no QR codes: `enrollment.qr` is not a
   `PairingMethod` here, so no path declares it.
12. **Capabilities follow what is given.** `text.display` from a `TextDisplay`, `text.input` from
   `text_input()`, `audio.capture` from a source, `audio.playback` from a sink, `audio.speech_activity`
   from a `vad`, `device.tools` from a `Tool` or a sink (the manifest lists them, `volume` built in), `device.update` from
   an `Updater`, `video.capture` from a `Camera`, `media.indicator` from a `MediaIndicator`. A manifest declaring one of them without it is refused (`Error::NotProvided`). Wake word engines without a `vad` are refused (`Error::NoVoiceActivity`): the speech after the word catches up by skipping silence. The word goes whole for `word_span` (the engine's delay plus 130 ms a letter of the longest spelling, the same in every SDK).
13. **The core never chooses what is installed.** An `Updater` asks the software's own source; the
   satellite installs only the newer version it found and reported, never one the core names, never
   an older one. A new version not welcomed within the grace period (60 s) reinstalls the one that ran
   before. The crate ships no updater: a driver gives one for the way its software is installed.
14. **Media sessions keep M1 to M7 in the SDK** (`sessions.rs`), whatever the driver does: a
   connection only for an `intent.media.open` of the link and what was given and `welcome` allowed
   (anything more is acknowledged, logged and refused whole), one call at a time, an end at `close`,
   `max_s` (its own clock) and when the link closes, the indicator on before the offer and off once
   nothing is sent, the voice hung up during a call and offered again after, a still picture as
   `media.snapshot` of the intent, no listening port (a test scans `src/`), a warning when a plain link is not allowed to film.
   The camera is on only while a session or a picture uses it.
15. **Waking keeps W1 to W7 in the SDK** (`wake.rs`), whatever the driver does: asleep, only silence
   goes out; awake from the word or `Observer::wake` until `intent.sleep` (any reason), `cancel()` or
   the loss of the link or the audio; `intent.listen` only within 3 s of the core's voice, confirmed by
   `observation.wake {by: listen}`. The word, its variants and its sensitivity are the household's,
   as the core last gave them (W7, `words.rs`): a model is fetched only for a format `WakeEngines`
   has an engine for, only from the core, with the token, checked (size and SHA-256) before it is
   kept or loaded, and when it cannot be used the same word and variants are heard by keyword
   spotting; `observation.wake_word` says what hears it, truthfully. Keyword spotting is not
   transcription: the decoder searches only the spelled word and variants. The sensitivity maps to
   sherpa-onnx's boost (`0.5 + s`) and threshold (`0.45 - 0.4 s`), the same formula in every Nestor
   SDK (`KeywordTuning`): change it only with the others. Spelling drops accents (NFD), upper-cases
   and cuts longest piece first from `tokens.txt`. Detection stays on the device. There is no continuous
   microphone, and no mute. The microphone is
   read for the satellite's whole life by `Gate::run`, opened again with a growing delay when it
   fails (cpal's `Microphone` fails its reads once unplugged), its detectors on a thread of their
   own, never on the runtime's workers; the voice reads the gate, a call taps the whole microphone.
   Woken with nobody to wake for, the link decides what to say (`Outlet::unreachable`). Engines of the `wake` feature
   have permissive licences only.

16. **What occupies the device is the SDK's to track** (`engaged.rs`): the voice awake, a call, a
   live view, a picture being taken, a tool running; the body hears the whole set each time it
   changes (`Body::engaged`), whatever the driver does. Each use is held while it lasts and released
   when it ends or its task is aborted (the link closed). The body is told in order with no lock
   held (it may read or change the set from `Body::engaged`); the voice follows the gate's last
   turn, whatever order two threads report it in. `Use::Conversation` begins on `intent.attention`
   only while the voice is held and ends with it, in the same set (a wake after a sleep told late
   starts without it).
17. **Tools answer once** (`tools.rs`): every `intent.tool.call` gets one
   `observation.tool.result`, `output` cut to 8,000 characters or `error` cut to 500 (tools not
   allowed, an unknown tool, arguments the tool's own JSON Schema refuses, the handler's error or
   panic, or still running after 9 s, before the core's 10 s). A tool's parameters are a JSON Schema
   of type object, checked against the meta-schema when the tool is made. `Use::Tool` is held only
   while the handler runs, past the 9 s too, until it really ends. Names, limits and texts are the
   same in every Nestor SDK.
   A sink brings the built-in tool `volume` (`volume.rs`; name, schema, risk `write`, step 15, texts
   and the linear gain the same in every Nestor SDK), refused to an application. Its level wraps the
   sink once in `VoiceSetup::open`, so everything played goes through it, and is kept as `volume` in
   the token file (omitted at 100, kept when the token is forgotten).
18. **`intent.acknowledge`** (`device.acknowledge`, declared by the SDK with a speaker or
   `expression.emotion`, refused by hand otherwise) carries a required `Meaning` (`heard`, `done`,
   `failed`) and calls `Body::acknowledge(meaning)` for every one; with a speaker allowed
   `audio.playback`, it plays the meaning's bundled cue when the meaning is in the builder's `cues`
   (all by default; the CLI's `--no-heard-cue` leaves `heard` out). A cue cuts the cue before it,
   never the recorded voice's words, plays nothing during a call, and is otherwise written whole
   between two packets of the core's voice (`media::play` takes the sink one
   packet at a time; one writer at a time, no lock held for a whole track); it is acknowledged like every intent. `intent.sleep` takes any reason
   (`ended`, `no_speech`, or one a newer core adds) and does the same for each.

19. **Only the core names ICE servers** (R1, `voice.rs`): every new peer connection, the voice's and
   each session's, uses exactly the servers of `welcome.ice`, then of each `intent.ice`, with their
   `username` and `credential`; a session already open keeps its own. The voice's connection is made
   again through newer servers once nothing occupies the device (`Engagement::at_rest`: asleep, no
   call, view, picture or tool), at once when it rests already, never during a conversation. There is
   no ICE option in the builder nor the CLI. webrtc-rs reaches STUN and TURN over plain UDP only:
   `stuns:`, `turns:`, `?transport=tcp`, and any URL its own parser refuses (or a TURN URL without
   credentials) are skipped, so one bad entry never fails a connection; each is said once
   (`ice-skipped`) the first time the core gives it. Credentials are never logged (`IceServer`'s `Debug` hides them).

## Conformance

The server's black-box suite (`nestor satellites conformance`, in the published `nestor-home`
package) runs a fake core and launches the binary once per scenario, three times over: as a
robot-less speaker (`audio.capture` + `audio.playback` + `device.identify`, `--test-audio`: a steady
tone for a microphone, since the core expects sound once it asks the device to listen), as a
camera that takes calls (the same with `--camera test-pattern`) and as a text satellite
(`text.input` + `text.display` + `device.identify`, `--text-only`). `{url}` is the core,
`{state}` a fresh folder for the token, and the enrollment code comes in `NESTOR_PAIRING_URI`. It
checks pairing with a device code and with an enrollment code, refused codes, Retry-After,
identify, the link and its hello, acks, text, audio both ways, no audio when not allowed, the wake
cycle (silence asleep, `intent.listen` only after the core's voice, silence after `intent.sleep`),
media sessions (none unasked, video and a call when asked, the end when told and at `max_s`, a still
picture), reconnection and a refused token:

```bash
cargo test --all-features --test conformance -- --nocapture --test-threads=1
# or by hand:
cargo build --features cli
uvx --from "nestor-home[voice,media]==$(cat .nestor-version)" nestor satellites conformance --deadline 15 -- \
  target/debug/nestor-satellite run --core {url} --room salon --id enceinte-salon --model conformance \
  --token-file {state}/token.json --test-audio --verbose
```

The server's version is pinned in `.nestor-version`, the one place to bump it (deliberately, after
reading the server's changelog). Against a local checkout of the server, set
`NESTOR_CONFORMANCE_FROM='../nestor[voice,media]'` (or replace the `--from` argument by hand). The test checks the exit status (0), that no line starts with
`FAIL`, and a few named checks; it is skipped when `uvx` is not on the PATH, and
`NESTOR_CONFORMANCE=required` (CI) makes that a failure.

## Code conventions

- Edition 2024, `rustfmt.toml` (width 120). English only. `unsafe` is forbidden; no `unwrap`,
  `expect` or `panic` in library code (clippy denies them; tests may).
- Errors: `thiserror` (`Error`, `ProtocolError`, `AudioError`); logs: `tracing`, never `println!`
  except in the CLI and the examples.
- Async: tokio; explicit timeouts (HTTP, opening the link, welcome, link silence, ICE gathering);
  every task of a link (audio) is aborted and the peer connection closed when it ends; `run_until`
  releases the audio devices.
- Keep the repository lean: no Markdown beyond README.md and this file.

## Tests

- Test behaviour, not implementation: one behaviour per test, named as a sentence.
- Hardware is replaced by doubles (`SilenceSource`, `ToneSource`, `RecordingSink`, a display/voice/body that
  notes what it is asked); the core by an axum fake (`tests/client.rs`, `tests/schemas.rs`) or the
  server's own suite (`tests/conformance.rs`).
- A real microphone, speaker, camera or Raspberry Pi is not exercised by the tests: say so when it
  matters. `V4l2Camera` is only type-checked for Linux.
- Keyword spotting runs for real once: the default model is fetched (17.6 MB, kept in the system's
  temporary folder) and spots "Nestor" in the bundled clip "I can't reach Nestor right now"; the
  household's word against a fake core uses noting engines (`tests/wake_word.rs`).
