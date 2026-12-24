# craftsec

Low-latency GPU remote desktop for a home LAN. One Rust program, used as both host and client.

## Set up

Unpack the zip from [Releases](https://github.com/Pigotka/craftsec/releases), or build the program yourself (see Develop).
Run `craftsec keygen` in that folder once, then copy `craftsec.exe` and `craftsec.key` to every PC. Everyone with the key can
control your PCs, so keep it private. The program is not signed, so Windows may warn before it first runs.

1. On each PC you want to control, as administrator: `craftsec install`. It shares the PC as a service, also at the
   sign-in screen and after a restart. It copies itself to `Program Files\craftsec` and opens UDP 47800 to the local
   subnet. Run it again to update. `craftsec stop` and `craftsec start` pause and resume it.
2. On your main PC: `craftsec connect PC-NAME`.

Run `craftsec` alone to see what a PC is set up for. `craftsec host` shares a PC only while its window is open; it is meant
for testing. Inside Remote Desktop it works only while that window is open and not minimised.

A host needs an NVIDIA GPU (driver 531+) and an active display. A PC without a monitor needs a virtual
display driver or a dummy plug; `craftsec displays` shows what can be captured. A client needs any GPU that decodes HEVC.

Ctrl+Alt+Shift plus: **Q** disconnect, **F** full screen/window, **I** immersive keys on/off, **M** relative mouse for games,
**D** diagnostics: frame rate, delay and where it comes from, lost data, input and sound, with a summary in plain words.
The client takes your keyboard and mouse only while it shows a current picture. If the host has none, it says why and
gives them back.
The clipboard is shared both ways: text, rich text and pictures up to 64 MB, but no files. What you copy on the client goes to
the host once you turn to its window. `connect --no-clipboard` turns it off.
You hear the host's sound; set its volume in the Windows volume mixer, or use `connect --no-sound`. The host needs an active
sound output, even if nothing is plugged into it.
Ctrl+Alt+Del cannot be forwarded; use Ctrl+Shift+Esc for Task Manager. `craftsec help` lists all options.

## How it works

Host: desktop duplication -> NVENC HEVC (no B-frames, endless GOP, one-frame rate buffer) -> encrypted UDP.
Client: UDP -> D3D11 video decoder -> video processor -> tearing present. Raw frames stay in video memory on both ends.

- `net.rs`: Noise handshake with the shared key, AES-GCM per packet, selective retransmission of lost fragments.
- `client.rs`: a low-level keyboard hook takes every key while the window has focus. Input events are repeated until the
  host confirms them and replayed exactly once, in order.
- The mouse cursor is drawn by the client from the host's cursor shape, so it moves without network delay.
- `capture.rs`: capture has its own D3D device, because `AcquireNextFrame` holds the device lock while it waits.
- `clip.rs`: clipboard transfer in acknowledged chunks beside the video, limited to about 200 Mbit/s.
- `diag.rs`: the diagnostics panel. It is drawn into the picture, because a window on top would cost a frame of delay.
- `sound.rs`: uncompressed sound, every packet sent twice. The client keeps about 20 ms waiting, more if packets arrive
  unevenly, and plays minimally faster or slower to match the host's clock.
- `service.rs`: keeps a SYSTEM host in the session that owns the screen; the client reconnects when that changes.

Not there yet: microphone, copying files, AMD/Intel hosts, HDR, 4:4:4 colour, several monitors at once.

## Develop

Needs [Rust](https://rustup.rs) with the `x86_64-pc-windows-gnu` toolchain, and GCC from [MinGW-w64](https://winlibs.com) on
PATH. `.\build.ps1` builds the program into `dist`; `cargo test` runs the tests. If your tools are not on PATH, set it in a
file `dev.local.ps1`, which `build.ps1` runs first and git ignores.

To release: raise `version` in `Cargo.toml`, push, and press **Run workflow** under Actions > Build and release. GitHub then
tests, builds and publishes the zip. Pushing the tag `vX.Y.Z` does the same.
`cargo test -- --ignored` checks system keys and needs an unlocked desktop.

Benchmark without a second PC:

    craftsec host --bind 127.0.0.1:47811 --test 5120x1440@120 --dry-input --stats
    craftsec connect 127.0.0.1:47811 --no-input --windowed 1600x450 --fps 120 --seconds 10 --stats

## License

[MIT](LICENSE). The NVENC bindings in `src/nv` come from the `nvidia-video-codec-sdk` crate, also MIT, with
[their own notice](src/nv/LICENSE-nvidia-video-codec-sdk).
