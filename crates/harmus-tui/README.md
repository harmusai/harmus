# harmus-tui

**The Harmus interactive interface**, built with
[OpenTUI](https://github.com/anomalyco/opentui) (the `opentui` Rust crate,
v0.9.18, linking OpenTUI's native renderer).

A split-footer chat layout: transcript in the OpenTUI `Scrollback`, prompt
in the `SplitFooter`. Agent turns run on worker threads (the engine,
`harmus-core`, is embedded as a library) and stream events into the
transcript through a throttled replay.

## Build

The `opentui` crate links OpenTUI's native library, which is downloaded per
platform — the repo does not vendor it:

```sh
# from the repo root — fetches into crates/opentui-native/lib and prints/exports the dir
sh scripts/fetch-opentui-native.sh

# then build with the env set
cd crates && OPENTUI_LIB_DIR=../opentui-native/lib cargo build -p harmus-tui
```

Linking is static by default, so the resulting binary is self-contained.
The native library includes FFmpeg under LGPL-2.1-or-later — ship the
license notices from the archive alongside the binary.

## Run

```sh
harmus-tui                                    # interactive
harmus-tui --model ollama/llama3.3            # pick a provider live
harmus-tui "explain this repository"          # with an initial prompt
```

| Key / command | Action |
| --- | --- |
| `Esc`, `Ctrl+C` | cancels a running turn; quits when idle |
| `Ctrl+L` | repaint |
| `/model <id>` | switch model mid-session |
| `/context` | list loaded markdown files |
| `/status` | session, model, token totals |
| `/clear`, `/help`, `/quit` | the obvious |

Harmus is a Fumaly project.
