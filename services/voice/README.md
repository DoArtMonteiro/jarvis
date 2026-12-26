# jarvis-voice

Donna's voice helper (ADR 0025): push-to-talk capture, speech recognition and speech synthesis in one process that the Core starts, stops and supervises. It reads the voice helper protocol on standard input and answers on standard output (`docs/protocol.md`); audio stays in its memory. It is Windows-first: CI builds and tests it on Windows only.

## Build

The crate is outside the Core's workspace because sherpa-onnx links native libraries. Use the sherpa-onnx 1.13.8 shared build for Windows x64 (`sherpa-onnx-v1.13.8-win-x64-shared-MT-Release.tar.bz2` from the sherpa-onnx releases; SHA-256 `6dffdc715a4465b989446a6105265d2cb345e7101591a17d35534b6758f6e8df`), extracted anywhere:

```powershell
$env:SHERPA_ONNX_LIB_DIR = "<extracted>\lib"
$env:PATH = "$env:SHERPA_ONNX_LIB_DIR;$env:PATH"  # the tests load the DLLs from there
cargo build --release
cargo test --release
cargo clippy --release --all-targets -- -D warnings
```

Without `SHERPA_ONNX_LIB_DIR` the sherpa-onnx build script downloads the libraries itself. Version 2.0 is not used: it removed the espeak-ng phonemiser that Piper voices need.

Copy `target/release/jarvis-voice.exe` and these DLLs from the `lib` folder of the extracted archive (`sherpa-onnx-c-api.dll`, `sherpa-onnx-cxx-api.dll`, `onnxruntime.dll`, `onnxruntime_providers_shared.dll`) to a folder of their own, and point `voice.helper` at the executable.

`--features inject` builds a test variant that reads the capture from `inject.wav` beside the executable instead of the microphone. It exists to exercise the pipeline without a person speaking; never configure it for use.

## Models

All from the sherpa-onnx `asr-models` and `tts-models` releases. Each `sha256` in the configuration is the digest of `sha256sum -t <files> | sha256sum` run in the model's folder, with the files in this order:

| Engine | Files |
| --- | --- |
| `whisper` (`file = "turbo"`) | `turbo-encoder.int8.onnx`, `turbo-decoder.int8.onnx`, `turbo-tokens.txt` |
| `kokoro` | `model.onnx`, `voices.bin`, `tokens.txt`, `lexicon-us-en.txt` (`lexicon-gb-en.txt` for `en-gb`) |
| `piper` (`file = "<voice>.onnx"`) | `<voice>.onnx`, `tokens.txt` |
| `supertonic` | `duration_predictor.int8.onnx`, `text_encoder.int8.onnx`, `vector_estimator.int8.onnx`, `vocoder.int8.onnx`, `tts.json`, `unicode_indexer.bin`, `voice.bin` |

Kokoro and Piper also read their `espeak-ng-data` folder, which the pin does not cover.

| Model | Licence | Note |
| --- | --- | --- |
| Whisper (OpenAI, via sherpa-onnx) | MIT | Multilingual; detects the language itself |
| Kokoro 82M v1.0 | Apache-2.0 | Donna is `bf_isabella`, speaker 22, with `lang = "en-gb"` (British lexicon). Speakers 0 to 10 are the American female voices, 20 to 23 the British (`bf_alice`, `bf_emma`, `bf_isabella`, `bf_lily`) |
| Supertonic 3 | MIT (code), OpenRAIL-M (weights) | Speakers 0 to 4 are the female styles F1 to F5, 5 to 9 the male M1 to M5. Portuguese is a generic `pt`: rejected for Sofia, which must sound European Portuguese |
| Piper `pt_PT-dii-high`, `pt_PT-miro-high` | CC BY-NC-SA 4.0 | Native European Portuguese, trained on a synthetic dataset; non-commercial. `dii` (female) is Sofia's voice |
| Piper `pt_PT-tugao-medium` | Dataset CC0 | One European Portuguese speaker |

## Measurements

On a Ryzen 7 7800X3D, CPU only, 8 threads, Windows 11 (`examples/bench.rs`, the same four sentences per language). The real-time factor (RTF) is synthesis time over audio length; WER is Whisper small's word error rate on the synthesised audio, a check of intelligibility only. Naturalness and accent need a person's ear.

| Voice | Load | First sentence | RTF | Memory | WER |
| --- | --- | --- | --- | --- | --- |
| Kokoro v1.0 fp32 `bf_isabella` (en-gb) | 0.9 s | 1.6 s | 0.25 | ~790 MB | not measured |
| Kokoro v1.0 fp32 `af_heart` | 0.9 s | 1.3 s | 0.26 | ~790 MB | 0.06 |
| Kokoro v1.0 int8 `af_heart` | 1.0 s | 4.9 s | 1.01 | ~590 MB | 0.06 |
| Supertonic 3 `en` F1 | 0.5 s | 1.2 s | 0.21 | ~560 MB | 0.03 |
| Supertonic 3 `pt` F1 | 0.5 s | 1.1 s | 0.19 | ~235 MB | 0.09 |
| Piper `pt_PT-dii-high` | 0.9 s | 0.14 s | 0.03 | ~150 MB | 0.35 |
| Piper `pt_PT-miro-high` | 0.9 s | 0.14 s | 0.03 | ~155 MB | 0.26 |
| Piper `pt_PT-tugao-medium` | 0.8 s | 0.13 s | 0.03 | ~125 MB | 0.35 |

The int8 Kokoro is four times slower than fp32 on this CPU, so the fp32 model is the default. Whisper transcribes at an RTF of about 0.2 (small) to 0.3 (turbo).

## Examples

- `bench`: the table above, writing every sample to `VOICE_BENCH_OUT` for listening.
- `say <engine> <dir> <lang|model> <speaker> <text...>`: says one sentence; with `SAY_OUT=<file.wav>` it writes the audio instead.
- `drive <exe> [models]`: runs the helper through the protocol (configure, speak, silence) and prints every frame with its time.
- `level [seconds]`: prints the default microphone's peak and level, without keeping the audio.
