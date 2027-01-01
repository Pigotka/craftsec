<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo-dark.svg">
    <img src="docs/logo-light.svg" alt="craftsec" width="420">
  </picture>
</h1>

<p align="center">
  Fast, encrypted remote desktop for your own Windows PCs
</p>

<p align="center">
  <a href="https://github.com/Pigotka/craftsec/releases/latest"><img src="https://img.shields.io/github/v/release/Pigotka/craftsec?color=1F6BE8" alt="Latest release"></a>
  <a href="https://github.com/Pigotka/craftsec/actions/workflows/release.yml"><img src="https://github.com/Pigotka/craftsec/actions/workflows/release.yml/badge.svg?branch=main" alt="Build and tests"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-1F6BE8" alt="MIT licence"></a>
</p>

<p align="center">
  <img src="docs/window.png" alt="The craftsec window: a list of PCs with their state on the left, settings of the chosen PC and the Connect button on the right" width="689">
</p>

Control another Windows PC on your home network as if you sat in front of it. The picture is captured, compressed and
decoded on the graphics cards, so it stays fast and smooth even at high resolutions and frame rates. Keyboard, mouse, clipboard
and sound are included, and everything is encrypted. One small program works on both ends.

## What you need

| | |
|---|---|
| **Host**, the PC you control | 64-bit Windows 10 or newer, an active display, and an NVIDIA graphics card with driver 531 or newer; AMD is [experimental](#hosts-with-an-amd-card) |
| **Client**, the PC you sit at | 64-bit Windows 10 or newer and a graphics card that decodes HEVC, as most do |
| Network | best the same local network, by cable; Wi-Fi, a [VPN or the internet](#from-another-network) work with less quality |

So far it has been tested on Windows 10 hosts only.

A host without a monitor needs a virtual display driver or a dummy HDMI plug. `craftsec displays` lists what can be captured.

A virtual display is only used while no monitor is connected. As soon as there is one, craftsec takes the virtual display off
the desktop, also during a connection, and shares the monitor instead. Windows brings it back when the last monitor is gone.
Each time, windows return to where they were with the same monitors, as long as the host has not restarted since. A monitor
that is switched off or shows another PC may still count as connected; then it is the one that is shared.

### Hosts with an AMD card

The host uses the card that its display is connected to. With NVIDIA nothing else is ever used. With AMD there is an encoder
of its own. It needs the full driver from AMD and a card that compresses HEVC, as most since 2016 do, but not the RX 6400 and
6500 XT.

**It has never run on a real AMD card**, only against an imitation of AMD's library. If you try it, please
[report](https://github.com/Pigotka/craftsec/issues) how it went, with the end of `host.log`.

## Set up

1. Unpack the zip from [Releases](https://github.com/Pigotka/craftsec/releases) and start `craftsec.exe`.
   The program is not signed, so Windows may warn before it first runs.
2. Press **Create a key**, once for all your PCs. It creates `craftsec.key` next to the program.
3. Copy `craftsec.exe` and `craftsec.key` to every PC. **Everyone with the key can control your PCs, so keep it private.**
4. On the host, in a terminal opened as administrator in that folder: `.\craftsec install`
5. On the client, start `craftsec.exe`, type the host's name or IP address, press **Add** and then **Connect**.

As long as there is no key next to the program, its window says so and offers to create one:

<p align="center">
  <img src="docs/first-start.png" alt="The window at the first start, with an empty list and the Create a key button at the bottom right" width="560">
</p>

`install` copies the program to `Program Files\craftsec`, runs it as a service and opens UDP port 47800 to the local subnet.
The host is then shared after every restart, also at the sign-in screen. To update, run `install` again with the new
version on the host and replace `craftsec.exe` on the client.

## From another network

The host at first accepts only PCs on its local network. `install --allow`, as administrator on the host, lets in others.
Later installs keep the choice, and `--allow lan` takes it back.

**With a VPN**, such as WireGuard. This is the safer way, because nothing is open to the internet.

1. Connect both PCs to the VPN.
2. On the host, allow the addresses that the VPN uses, for example: `.\craftsec install --allow 10.8.0.0/24`
3. On the client, add the host by its address in the VPN.

**With a forwarded port.** The host's router needs a public IPv4 address, which some providers do not give you.

1. In the router, forward UDP port 47800 to the host.
2. On the host: `.\craftsec install --allow anyone`. If you always connect from the same public address, allow only that one.
3. On the client, add the public address of the host's network. If the router uses another port, write it as `ADDRESS:PORT`.

With `--allow anyone`, `craftsec.key` is all that keeps strangers out, so guard it well. Without the key, the host does not
even answer, so a wrong key also shows as "Not answering".

The picture can use at most the upload speed of the host's internet connection. Start with the quality **Slow network**.
Every input and frame also takes as long as data needs between the two places.

## Your PCs

`craftsec.exe` opens [the window at the top of this page](docs/window.png):

| Part | What it is for |
|---|---|
| Name or IP address, **Add** | put another PC on the list |
| List on the left | your PCs and the state of each; double-click one to connect |
| **Remove** | take the chosen PC off the list |
| **Quality**, **Frame rate limit**, **Data limit** | how much the chosen PC may send, see below |
| **Full screen** | start in full screen instead of a window |
| **Play its sound here**, **Share the clipboard** | leave sound or clipboard out by unticking them |
| **Show diagnostics** | start with the [diagnostics](#diagnostics) panel shown |
| **Connect** | control the chosen PC; the settings above are remembered for each PC |
| Last lines | what to do if something is wrong, and whether this PC itself is shared |

The window asks each PC every few seconds how it is:

| State | |
|---|---|
| Ready | you can connect |
| In use by another PC | you can connect too, but that disconnects the other one |
| Has a different key | copy the same `craftsec.key` to both PCs and run `install` on the host again |
| Not answering | the PC is off, asleep or not shared |
| Name not found | no PC with this name is on the network; try its IP address |

**Quality** sets the two limits below it, and you can also mix your own:

| Quality | Frame rate limit | Data limit |
|---|---|---|
| Best picture, for a fast cable | that of your monitor | 150 Mbit/s |
| Standard, for a cable | that of your monitor | 80 Mbit/s |
| Wi-Fi | 60 | 30 Mbit/s |
| Slow network | 30 | 10 Mbit/s, sound compressed |
| Very slow network | 20 | 4 Mbit/s, sound compressed |

Sound needs about 3 Mbit/s more, compressed about 1. If the network cannot take the chosen amount, the picture gets coarser
by itself instead of late, and better again when there is room. Choosing the right quality still makes the start smoother.

The list is kept in `%APPDATA%\craftsec\pcs.txt`. You can close the window while you are connected.

## While connected

Hold **Ctrl+Alt+Shift** and press:

| Key | |
|---|---|
| **Q** | disconnect |
| **F** | full screen or window |
| **H** | minimise, also from full screen; click it in the taskbar to return |
| **D** | show or hide diagnostics |
| **I** | send Win, Alt+Tab and similar keys to the host, or keep them here |
| **M** | mouse mode for games, which need movement instead of a position |

- **Keyboard and mouse** go to the host only while you see its current picture. If the picture stops, you get them back and
  the window says why.
- **Clipboard** works both ways for text, formatted text and pictures up to 64 MB, not for files. What you copy on the client
  is sent when you turn to the host's window. What is copied on the host while you are connected is sent at once.
- **Sound** of the host plays on the client. Set its volume in the Windows volume mixer.
- **Ctrl+Alt+Del** cannot be sent. Use Ctrl+Shift+Esc for Task Manager.

## Commands

| Command | |
|---|---|
| `craftsec` | open the window with your PCs |
| `craftsec connect PC-NAME` | control that PC, without the window |
| `craftsec status` | show what this PC is set up for |
| `craftsec keygen` | create a key |
| `craftsec install` | share this PC, or update it \* |
| `craftsec stop`, `craftsec start` | pause and resume sharing \* |
| `craftsec uninstall` | stop sharing for good \* |
| `craftsec displays` | list graphics cards and displays |
| `craftsec help` | list all options |

\* as administrator

Useful options of `connect`:

| Option | |
|---|---|
| `--windowed 1600x900` | open in a window instead of full screen |
| `--fps 60` | limit the frame rate; the default is that of your monitor |
| `--mbps 40` | limit the data rate of the picture; the default is 80 |
| `--no-clipboard`, `--no-sound` | leave these out |
| `--diag` | start with diagnostics shown |

To share another display than the first one, use `craftsec install --display N`. With an N other than 0, craftsec leaves the
arrangement of displays alone, so a virtual display can stay on next to a monitor. For `--allow`, see
[From another network](#from-another-network).

## Diagnostics

**Ctrl+Alt+Shift+D** shows, once a second, how well the connection runs. Green is good, yellow is worth a look, red is a
problem, and **Summary** names the most likely cause.

<p align="center">
  <img src="docs/diagnostics.png" alt="The diagnostics panel with a line for each measured value and a chart of the delay" width="528">
</p>

The picture shows a test on a single PC, so a real network adds to these times.

| Line | Meaning | If it is yellow or red |
|---|---|---|
| Delay | time from capture on the host to your screen | see which of the next three stands out |
| Host | compressing and sending a frame, processor load | lower the frame rate limit, or close what loads the host |
| Network | time to the host and back | use a cable instead of Wi-Fi |
| This PC | decoding and drawing a frame, processor load | close what loads this PC |
| Data | data rate, and how much got lost; "held at" means the network takes no more | use a cable, or choose a lower quality |
| Input | time until the host confirms a key or mouse event | usually the network |
| Sound | sound kept waiting to bridge gaps, and dropouts | usually the network |

The chart shows the delay of the latest frames and moves with every frame. Its bars turn yellow or red for a high delay, and for
every second in which a line above was yellow or red. Few or no frames per second are normal while nothing moves on the screen.

## If something does not work

| Problem | Try |
|---|---|
| Coloured text looks smeared | Use version 0.3.1 or newer on both PCs. For the sharpest text, use full screen on a monitor with the host's resolution, so that nothing is scaled. |
| "No answer" when connecting | Run `craftsec status` on the host to see if it is shared. Both PCs need the same `craftsec.key`. From outside its local network, see [From another network](#from-another-network). |
| "No picture to send" | The host needs an active display on its NVIDIA or AMD card. Close any Remote Desktop session to it. |
| No sound | The host needs an active sound output, even if nothing is plugged into it. |
| Clipboard, sound or host details are missing | Use the same version on both PCs. |

The host writes a log to `host.log` in `Program Files\craftsec`.

## How it works

Host: desktop duplication -> NVENC HEVC, or AMF on AMD cards (no B-frames, endless GOP, one-frame rate buffer) -> encrypted UDP.
Client: UDP -> D3D11 video decoder -> shader -> tearing present. Raw frames stay in video memory on both ends.

- `encoder.rs`: a frame is encoded in 8 slices, 4 on slow networks. Each one is sent as soon as it is ready, while the
  rest is still being encoded, so the time on the network hardly adds to the delay.
- `amd`: the encoder for AMD cards. `codec.rs` picks one of the two when a client connects. On AMD, a frame is sent once it
  is complete.
- `gfx.rs`: asks NVIDIA cards to run at full clock while the picture changes. They take our short bursts of work for little
  load, and would clock down and need longer for every frame. It costs a few watts, and ends after 5 seconds without change.
- `net.rs`: Noise handshake with the shared key, AES-GCM per packet, selective retransmission of lost fragments.
  The handshake also finds out whether packets of 1400 bytes arrive whole, or only those of 1200, as in some VPNs.
  Windows gets up to 16 packets with one call and cuts them apart itself, which takes a fraction of the time.
- `client.rs`: a low-level keyboard hook takes every key while the window has focus. Input events are repeated until the
  host confirms them and replayed exactly once, in order.
- The mouse cursor is drawn by the client from the host's cursor shape, so it moves without network delay.
  Windows has no cursor to show on a host without a mouse, so Mouse Keys are turned on there during the connection.
  With Num Lock off, the numeric keypad then moves the pointer.
- `capture.rs`: capture has its own D3D device, because `AcquireNextFrame` holds the device lock while it waits.
- `screens.rs`: takes a virtual display off the desktop while a monitor is connected, and puts windows back when the monitors
  change.
- `colour.rs`: video has colour at half the resolution, which smears coloured text. A second, small video stream carries what
  is missing. It is sent when the image comes to rest, and five times a second for the resting parts while others move.
- `clip.rs`: clipboard transfer in acknowledged chunks beside the video, limited to about 200 Mbit/s, or to half the data
  limit on slow networks.
- `throttle.rs`: the client watches losses and how long packets queue, and tells the host how much data to send.
  After a hiccup the rate returns by itself, also while the picture needs little data.
- `launcher.rs`: the window with your PCs. Its question "could I connect?" does not disturb a running session, and each
  connection it starts is a process of its own.
- `diag.rs`: the diagnostics panel. It is drawn into the picture, because a window on top would cost a frame of delay.
- `sound.rs`: uncompressed sound, every packet sent twice. The client keeps about 20 ms waiting, more if packets arrive
  unevenly, and plays minimally faster or slower to match the host's clock.
- `service.rs`: keeps a SYSTEM host in the session that owns the screen; the client reconnects when that changes.

Not there yet: microphone, copying files, Intel hosts, HDR, several monitors at once.

## Develop

Needs [Rust](https://rustup.rs) with the `x86_64-pc-windows-gnu` toolchain, and GCC from [MinGW-w64](https://winlibs.com) on
PATH. `.\build.ps1` builds the program into `dist`; `cargo test` runs the tests. If your tools are not on PATH, set it in a
file `dev.local.ps1`, which `build.ps1` runs first and git ignores. `build.rs` adds the icon with `windres`, a part of MinGW-w64.

Every push to `main` makes a release: GitHub tests, builds and publishes the zip. It takes the version from `Cargo.toml`, or the
next free number if that one is released already: 0.7.0, 0.7.1, 0.7.2 and so on. For a bigger step, raise `version` in
`Cargo.toml` and run `cargo build`, which updates `Cargo.lock`. The repository keeps the version you set, so your own builds show that one.
`cargo test -- --ignored` checks system keys and needs an unlocked desktop.

Benchmark without a second PC:

    craftsec host --bind 127.0.0.1:47811 --test 5120x1440@120 --dry-input --stats
    craftsec connect 127.0.0.1:47811 --no-input --windowed 1600x450 --fps 120 --seconds 10 --stats

To see whether a change makes things faster, compare builds with `tools/bench.py`. It runs them in turns through several
scenes, and also through a simulated cable if you compile `tools/wire.rs`:

    python tools/bench.py 3 6 qhd60,wide60 old.exe new.exe

## License

[MIT](LICENSE). The NVENC bindings in `src/nv` come from the `nvidia-video-codec-sdk` crate, also MIT, with
[their own notice](src/nv/LICENSE-nvidia-video-codec-sdk). `src/amd/amf.rs` was written after AMD's AMF headers, also
[MIT](src/amd/LICENSE-amf).
