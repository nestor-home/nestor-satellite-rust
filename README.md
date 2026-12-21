# nestor-satellite

Rust SDK to write **satellites** for [Nestor](https://nestorhome.dev): devices (a screen and a
keyboard, a Raspberry Pi speaker, a robot) that pair with a Nestor server, hold one WebSocket link to
it, carry out its intents, report what they observe and talk with the assistant in writing, aloud or
both, following the `nestor.satellite/1` protocol. A device with a camera can be watched, and one with
a microphone and a speaker called, in sessions a person opens in Nestor. It does not depend on the
Nestor server.

**Documentation:** [nestorhome.dev/docs/sdks/rust](https://nestorhome.dev/docs/sdks/rust/)
(features, pairing options, the command, conformance); the API on
[docs.rs](https://docs.rs/nestor-satellite).

| Feature | Adds                                                                                    |
| ------- | --------------------------------------------------------------------------------------- |
| (none)  | pairing, the link, intents, observations, text (`text.input`, `text.display`)           |
| `voice` | WebRTC audio (Opus) with your own `AudioSource`/`AudioSink`, the device code said aloud, calls |
| `audio` | `voice` with the machine's microphone and speaker (cpal)                                |
| `wake`  | `voice` with the household's wake word (sherpa-onnx keyword spotting) and voice activity (Earshot) |
| `video` | `voice` with a `Camera` filmed in VP8 (pure Rust) and still pictures in JPEG            |
| `cli`   | the `nestor-satellite` command                                                          |

Capabilities follow what the satellite is given: a text display declares `text.display`,
`text_input()` declares `text.input`, a microphone `audio.capture`, a speaker `audio.playback`, a
voice activity detector `audio.speech_activity`, a camera `video.capture`, a media indicator
`media.indicator`, tools or a speaker (its built-in `volume` tool) `device.tools`, and a speaker or `expression.emotion` `device.acknowledge`.

WebRTC connects through the STUN and TURN servers the core gives (rule R1), never others. When the
core renews them, the voice reconnects through the new ones as soon as the device is asleep and
nothing occupies it, never during a conversation; an open camera or call session keeps its own. webrtc-rs
reaches them over plain UDP only: `stuns:`, `turns:`, TURN over TCP and any URL it cannot read are
skipped, and said so.

A screen with a keyboard, no WebRTC:

```rust
use nestor_satellite::{Device, IDENTIFY, Manifest, Satellite, TokenStore};

#[tokio::main]
async fn main() -> nestor_satellite::Result<()> {
    let device = Device::new("ecran-cuisine", "raspberry-pi-zero", "cuisine")?;
    let tokens = TokenStore::new("~/.config/nestor-satellite/ecran-cuisine.json");
    let satellite = Satellite::builder("http://nestor.local:8471", Manifest::new(device, [IDENTIFY])?, tokens)
        .text_display(|text: &str, _last: bool| println!("{text}"))
        .text_input()
        .build()?;
    let keyboard = satellite.observer();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let _ = keyboard.input_text(&line); // false while not connected
        }
    });
    satellite.run().await // pairs once, then reconnects
}
```

A speaker (`cargo add nestor-satellite --features audio`):

```rust
use nestor_satellite::devices::{Microphone, Speaker};
use nestor_satellite::{Behavior, Body, Device, IDENTIFY, Manifest, Meaning, Satellite, TokenStore};

struct Led;
impl Body for Led {
    fn behavior(&self, behavior: Behavior) {
        println!("attitude: {behavior}"); // light the ring, from a task of its own
    }
    fn acknowledge(&self, meaning: Meaning) {
        println!("flash: {meaning}"); // heard, done or failed: a short flash of its own colour
    }
}

#[tokio::main]
async fn main() -> nestor_satellite::Result<()> {
    let device = Device::new("enceinte-salon", "raspberry-pi-4", "salon")?;
    let tokens = TokenStore::new("~/.config/nestor-satellite/enceinte-salon.json");
    let satellite = Satellite::builder("http://nestor.local:8471", Manifest::new(device, [IDENTIFY])?, tokens);
    satellite.body(Led).source(Microphone::new()).sink(Speaker::new()).build()?.run().await
}
```

The microphone goes to Nestor only while the device is awake; asleep, it sends silence. Something
wakes it: the household's word, heard on the device, or a person through its program (a button, a
touch). Nestor
puts it back to sleep once the conversation ends or nothing more is said to it, and may keep
listening right after a question it asked aloud. A device with no trigger never sends its microphone otherwise. Woken while Nestor cannot be
reached, a device with a speaker says so in its own recorded voice and goes back to sleep.

```rust
use nestor_satellite::detectors::{EarshotVad, KeywordEngine}; // --features wake
use nestor_satellite::{WakeEngines, wire::WakeSetting};

let satellite = Satellite::builder("http://nestor.local:8471", manifest, tokens)
    .source(Microphone::new())
    .sink(Speaker::new())
    .wake_engines(WakeEngines::new().keywords(KeywordEngine::new("/var/cache/my-driver"))) // hears the word Nestor gives
    .wake_word(WakeSetting::new("Nestor", ["Nester"], 0.5)?) // until Nestor gives the household's
    .vad(EarshotVad::default()) // audio.speech_activity: says when people speak while it sleeps, sending no sound
    .body(MyBody) // MyBody::engaged(uses): what occupies the device, to show it
    .build()?;
let button = satellite.observer();
// from any thread: button.wake() wakes it, button.cancel() cuts it off
```

A household has one wake word, with written variants (other spellings that should wake it too) and
a sensitivity from 0 to 1 (higher wakes more easily, and more often by mistake). Nestor gives them
to each satellite when it connects and again when they change, with `model` only when the household
has one; the satellite reports what hears the word (`observation.wake_word`, with `error` only when
something went wrong). Detection stays on the device.

`KeywordEngine` hears any word by keyword spotting with sherpa-onnx. This is not transcription: the
word and each variant are spelled into the model's pieces, and the transducer's decoder searches only
for those sequences. Spelling drops accents (NFD, combining marks removed), upper-cases, splits words
at spaces and punctuation other than an apostrophe, and cuts each word longest piece first from the
model's `tokens.txt`. A variant the model cannot spell is left out with a warning; a word it cannot
spell is reported as an error. Every spelling is one keyword line, labelled with the word, with a
boosting score and a trigger threshold set by the sensitivity `s`, the same in every Nestor SDK:

```text
boost     = 0.5 + s         (0.5 to 1.5)
threshold = 0.45 - 0.4 * s  (0.45 to 0.05)
```

At 0.5 they are sherpa-onnx's own defaults (1.0 and 0.25); each line carries both with 3 decimals,
e.g. `▁NE S TOR :1.000 #0.250 @Nestor` (a label has no space: "hey Nestor" is `@hey_Nestor`). A wake
says the household's word, whichever spelling was heard, with the threshold, 3 decimals, as its score. The default model is the English
[`sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01`](https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2)
(Apache-2.0, 17,626,723 bytes), fetched once into the folder given and checked against its size and
pinned SHA-256; `KeywordEngine::with_model` takes another model's folder instead.

A household may also have a model trained elsewhere for its word, with a declared format.
`WakeEngines` is a registry by format: `.model("<format>", engine)` adds an engine for one, and a
`WakeWordEngine` receives the word, its variants, its sensitivity and, for a model's engine, the
model file. The satellite fetches a model only when it has an engine for its format, from Nestor
with its token, checks its size and SHA-256 and keeps it by digest next to the token. When the format
has no engine, or the model cannot be fetched, checked or loaded, it keeps keyword spotting on the
same word and variants and says why. No engine for a model format ships with this crate.

The `wake` feature links sherpa-onnx's prebuilt static library (Apache-2.0, with ONNX Runtime), which
its build script downloads from GitHub for macOS and Linux, x86_64 and arm64. Earshot (MIT or
Apache-2.0) is pure Rust. `WakeWordEngine`, `WakeWord` and `VoiceActivity` are traits: plug another
engine in.

What occupies the device is told to the body as one set, each time it changes:
`Body::engaged(&BTreeSet<Use>)`, with `Use::Voice` (awake), `Call`, `Live` (filmed for a person; a video call is both),
`Snapshot` (a picture being taken) and `Tool` (a tool running). A robot raises its head while the
set is not empty and lowers it once it is; `observer.engaged()` reads it from anywhere.
`Body::attention(Attention)` says how far to turn to the person while awake: `Glance` on every wake,
just before `Use::Voice` (a light, quick sign: one request, then back to sleep), then `Conversation`
when Nestor says the exchange goes on (`intent.attention`: head up, following the person). Sleep
ends it, when `Use::Voice` leaves the set.

Nestor tells the device what it makes of a turn without words, with `intent.acknowledge` and a
`Meaning`: `Heard` (it heard the person and is at work on it; again while the answer is slow),
`Done` (a quick action asked aloud was done, nothing will be said) or `Failed` (it could not answer,
no words will come). The SDK calls `Body::acknowledge(meaning)` (a tilt of the head, a nod, a shake)
and, with a speaker the household allowed, plays the meaning's short bundled cue: a soft note, a
chime, a low tone. `.cues([Meaning::Done, Meaning::Failed])` leaves out the cue of a heard turn; the
body receives every meaning either way. The satellite declares `device.acknowledge` when it can show
it (a speaker, or `expression.emotion`); Nestor sends the intent only then. A cue cuts the cue
before it but never the device's recorded voice, plays nothing during a call, and is otherwise
played whole between two packets of Nestor's voice.

A device can offer tools of its own to the assistant, in the conversations that go through it (at
most 20). Each has a name, what it does (in English, for the model), the JSON Schema of its
arguments, a risk (`Risk::Read` or `Risk::Write`) and an async handler; the satellite declares
`device.tools` and lists them in its manifest:

```rust
use nestor_satellite::{Risk, Tool};
use serde_json::json;

let nod = Tool::new(
    "nod",
    "Nod the robot's head, a small robot in the room, to agree or greet.",
    json!({"type": "object", "properties": {"times": {"type": "integer", "minimum": 1, "maximum": 3}}}),
    Risk::Write,
    move |arguments| {
        let robot = robot.clone(); // each call gets its handle to the driver's robot
        async move {
            let times = arguments.get("times").and_then(|t| t.as_u64()).unwrap_or(1);
            robot.nod(times).await.map_err(|e| e.to_string())?; // the driver's own, within its safety limits
            Ok::<_, String>(format!("nodded {times} times"))
        }
    },
)?;
let satellite = Satellite::builder(core, manifest, tokens).tool(nod).build()?;
```

The SDK answers each call once: the handler's text (cut to 8,000 characters), or its error as text
(cut to 500). Arguments the schema refuses never reach the handler; a tool the device does not have
("this device has no tool <name>"), refused arguments, a handler that panics, tools the household did
not allow, or a handler still running after 9 s (Nestor waits 10) answer with an error. A handler
past its time is not cut: the device stays engaged in `Use::Tool` until it ends.

A device with a speaker (`--features voice`) has one tool built in, `volume`: the assistant turns
the sound up or down by 15, or sets it from 0 to 100 (`{"change": "set", "level": 40}`). The level
is a gain on everything the speaker plays (Nestor's voice, a call, the cues, the device code), 100
by default, and is kept next to the token across restarts. The driver reads and changes it too,
from hardware buttons for instance; an application tool named `volume` is refused:

```rust
let satellite = Satellite::builder(core, manifest, tokens).sink(Speaker::new()).build()?;
let volume = satellite.volume().expect("a speaker"); // a handle, usable while the satellite runs
volume_up_button.on_press(move || { volume.set(volume.level().saturating_add(15)); });
```

A camera (`--features video`) is filmed only in a session a person opens in Nestor, and a
microphone with a speaker also takes calls. The SDK keeps the rules itself: it connects only when its
link asks, for what it was allowed, ends the session when told, at its time limit or when the link
drops, hangs up the assistant's voice during a call, and never listens on a port.

```rust
use nestor_satellite::camera::V4l2Camera; // or TestPattern::default() to try

let satellite = Satellite::builder("https://nestor.example.org", manifest, tokens)
    .camera(V4l2Camera::new("/dev/video0").with_size(1280, 720)) // video.capture
    .source(Microphone::new()) // a call needs both
    .sink(Speaker::new())
    .media_indicator(|active: bool| led.set(active)) // media.indicator: on while filmed or heard
    .build()?;
```

`Camera` is a trait: `V4l2Camera` reads YUYV images from a Linux camera (a webcam, the Raspberry Pi
camera through its V4L2 driver). Nestor lets a device film only over TLS (`https://`), or on the
core's machine. This SDK reads no QR codes: the camera does not pair.

A driver that updates itself when a person asks in Nestor gives an `Updater` (where its package
comes from, how a version is installed) and names its package in the manifest:
`Manifest::new(device, [IDENTIFY])?.with_software(Software::new("my-driver", env!("CARGO_PKG_VERSION"))?)`,
then `.updater(my_updater)` on the builder. It reports newer versions once connected and once a day,
installs only the one it found, starts again on it, and goes back if the new one is not welcomed
within 60 s.

The command, with nothing to write (a microphone and a speaker, or the terminal):

```bash
cargo install nestor-satellite --features cli
NESTOR_PAIRING_URI='nestor+http://nestor.local:8471/?code=K7QF2M9X' nestor-satellite run --room salon
nestor-satellite run --core http://nestor.local:8471 --room bureau --text-only   # lines in, answers out
nestor-satellite run --core https://nestor.example.org --room entree --camera /dev/video0  # watched, called
nestor-satellite run --core http://nestor.local:8471 --room salon --wake-word "Nestor" \
  --wake-variants "Nester,Nestore" --wake-sensitivity 0.6  # until Nestor gives its word; --keywords-model <dir> for another model
nestor-satellite run --core http://nestor.local:8471 --room bureau --enter-to-talk   # Enter talks, Enter cuts off
nestor-satellite run --core http://nestor.local:8471 --room chambre --no-heard-cue   # silent while Nestor works
```

Building needs Rust 1.95+ and a C compiler; the `voice` feature also needs `cmake`, and on Linux
the `audio` feature ALSA (`apt install libasound2-dev pkg-config`). The recorded voice that says device
codes is shared under CC BY 4.0, the cues under CC0: see [`voice/LICENSE`](voice/LICENSE).

## Development

```bash
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings && cargo test --all-features
cargo clippy --all-targets -- -D warnings && cargo test   # without voice
```

The tests run the published server's black-box conformance suite against the `nestor-satellite`
binary when `uvx` is on the PATH (server version in `.nestor-version`); see [AGENTS.md](AGENTS.md).

A pre-push hook checks the format of the pushed files and runs clippy (`lefthook.yml`). Install
[lefthook](https://lefthook.dev) (`brew install lefthook` or `npm i -g lefthook`), then run
`lefthook install` once in the clone.

## Releases

release-please (`release.yml`) opens the release pull request; merging it tags `vX.Y.Z`, creates
the GitHub Release and publishes the crate. The tag push runs `binaries.yml`, made by
[dist](https://opensource.axo.dev/cargo-dist/) from `dist-workspace.toml`, which builds the binaries
and attaches them to that release. dist always writes its workflow as `release.yml`: after changing
`dist-workspace.toml`, comment out `allow-dirty`, run `dist generate`, move the new `release.yml`
to `binaries.yml` (named "Binaries"), restore `release.yml` with `git checkout`, and put
`allow-dirty` back; `dist plan` must pass.

## License

MIT
