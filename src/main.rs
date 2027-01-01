mod amd;
mod capture;
mod client;
mod clip;
mod codec;
mod colour;
mod decoder;
mod diag;
mod encoder;
mod gfx;
mod hevc;
mod host;
mod input;
mod launcher;
mod net;
mod nv;
mod proto;
mod render;
mod screens;
mod service;
mod sound;
mod throttle;

use anyhow::{anyhow, bail, Context, Result};
use std::net::SocketAddr;
use std::path::PathBuf;

const HELP: &str = "\
craftsec - see and control another PC on your network

EVERYDAY
  craftsec                        open the window with your PCs
  craftsec connect PC-NAME        control that PC from here
  craftsec status                 what this PC is set up for, and what to do next

ON EACH PC YOU WANT TO CONTROL (as administrator)
  craftsec install                share this PC from now on; run it again to update
  craftsec stop | start           pause or resume sharing
  craftsec uninstall              stop sharing for good

WHILE CONNECTED, Ctrl+Alt+Shift plus
  Q disconnect   F full screen/window   I send Win, Alt+Tab etc. on/off   M mouse mode for games
  H minimise   D diagnostics: frames, delay, network and what is slow

ONCE, FOR ALL PCS
  craftsec keygen                 create craftsec.key; keep a copy next to craftsec.exe on every PC

OPTIONS
  connect  --windowed [WxH]  --fps N  --mbps N (default 80)  --vsync  --stats
           below 25 Mbit/s, sound is compressed and the clipboard is sent more slowly
           --no-clipboard      do not share copied text and pictures
           --no-sound          do not play the other PC's sound
           --diag              start with the diagnostics shown
  install  --display N       which display, as listed by `craftsec displays`
           --allow WHO       who may connect besides the local network: addresses such as 10.8.0.0/24
                             for a VPN, \"anyone\" for a port forwarded by your router, or \"lan\" for nobody else;
                             later installs keep it
  any      --key FILE

FOR TESTING
  craftsec host [--display N] [--bind ADDR:PORT] [--stats]   share only while this window is open
  host --test WxH@FPS [--text] --dry-input --drop N --fault SECOND; connect --no-input --background --plain-colour --whole-frames --drop N --seconds N --dump FILE.bmp
  gui [--list FILE] [--background]
";

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, n: &str) -> bool {
        let i = self.0.iter().position(|a| a == n);
        i.map(|i| self.0.remove(i)).is_some()
    }
    fn value(&mut self, n: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|a| a == n) else { return Ok(None) };
        self.0.remove(i);
        if i >= self.0.len() {
            bail!("{n} needs a value");
        }
        Ok(Some(self.0.remove(i)))
    }
    fn parse<T: std::str::FromStr>(&mut self, n: &str) -> Result<Option<T>> {
        self.value(n)?.map(|v| v.parse().map_err(|_| anyhow!("bad value for {n}: {v}"))).transpose()
    }
    fn done(self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { bail!("unknown argument: {}", self.0.join(" ")) }
    }
}

fn size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
    ((160..=8192).contains(&w) && (160..=8192).contains(&h)).then_some((w & !1, h & !1))
}

fn refresh_rate() -> u16 {
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    let mut d = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let ok = unsafe { EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut d) };
    if ok.as_bool() && d.dmDisplayFrequency >= 50 { d.dmDisplayFrequency as u16 } else { 60 }
}

fn status(key: &std::path::Path) {
    use service::State::*;
    let name = host::pc_name();
    println!("craftsec - see and control another PC on your network\n\nTHIS PC ({name})");
    let state = service::state();
    println!("  Sharing  {}", match state {
        Running => "on: your main PC can connect to it",
        Stopped => "off: installed, but stopped",
        NotInstalled => "not set up: this PC cannot be controlled",
    });
    if state != NotInstalled {
        println!("  Open to  {}", service::open_to());
    }
    let ok = net::load_key(&key.to_path_buf()).is_ok();
    println!("  Key      {}", if ok { "found" } else { "missing: copy craftsec.key from your other PC into this folder" });
    println!("\nWHAT TO DO");
    println!("  Control another PC from here:   craftsec     (opens a window with your PCs)");
    match state {
        Running => println!("  Control this PC from another:   run there: craftsec connect {name}"),
        Stopped => println!("  Share this PC again:            craftsec start     (as administrator)"),
        NotInstalled => println!("  Let others control this PC:     craftsec install   (as administrator)"),
    }
    println!("  Everything else:                craftsec help");
}

/// True if the program was double-clicked: its console closes when it ends.
fn own_console() -> bool {
    unsafe { windows::Win32::System::Console::GetConsoleProcessList(&mut [0; 2]) == 1 }
}

fn main() {
    let r = run();
    if let Err(e) = &r {
        eprintln!("Error: {e:#}");
    }
    if own_console() && r.is_err() {
        println!("\nPress Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    if r.is_err() {
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    unsafe {
        use windows::Win32::Media::timeBeginPeriod;
        use windows::Win32::System::Threading::*;
        use windows::Win32::UI::HiDpi::*;
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
        timeBeginPeriod(1);
    }
    let mut a = Args(std::env::args().skip(1).collect());
    if a.0.is_empty() {
        return launcher::detach();
    }
    let cmd = a.0.remove(0);
    let key_path = match a.value("--key")? {
        Some(p) => PathBuf::from(p),
        None => net::default_key_path()?,
    };
    match cmd.as_str() {
        "gui" => {
            let file = a.value("--list")?.map_or_else(launcher::default_file, |f| Ok(PathBuf::from(f)))?;
            let quiet = a.flag("--background");
            a.done()?;
            launcher::run(key_path, file, quiet)?;
        }
        "status" => {
            a.done()?;
            status(&key_path);
        }
        "start" | "stop" => {
            a.done()?;
            service::switch(cmd == "start")?;
        }
        "help" | "--help" | "-h" | "/?" => print!("{HELP}"),
        "keygen" => {
            a.done()?;
            net::generate_key(&key_path)?;
            println!("Created {}\nKeep a copy next to craftsec.exe on every PC. Anyone who has this file can control them.", key_path.display());
        }
        "displays" => {
            a.done()?;
            for (_, d) in gfx::adapters()? {
                println!("GPU: {}", gfx::wide_str(&d.Description));
            }
            let all = capture::outputs()?;
            if all.is_empty() {
                println!("no active displays");
            }
            for (i, o) in all.iter().enumerate() {
                let r = o.rect;
                println!("display {i}: {} {}x{} at {},{} on {}", o.name, r.right - r.left, r.bottom - r.top, r.left, r.top, o.adapter_name);
            }
        }
        "host" => {
            if !a.0.iter().any(|x| x == "--bind") && service::state() == service::State::Running && !service::is_child() {
                bail!(
                    "this PC is already shared by the installed service, so there is nothing to start. On your main PC run: craftsec connect {}",
                    host::pc_name()
                );
            }
            let bind = a.parse::<SocketAddr>("--bind")?.unwrap_or(SocketAddr::from(([0, 0, 0, 0], proto::DEFAULT_PORT)));
            let test = a
                .value("--test")?
                .map(|t| {
                    let (s, f) = t.split_once('@')?;
                    let (w, h) = size(s)?;
                    Some((w, h, f.parse().ok().filter(|f| (1..=500).contains(f))?))
                        .map(|(w, h, f)| (w, h, f))
                })
                .map(|t| t.context("--test wants WxH@FPS"))
                .transpose()?;
            let o = host::Opts {
                bind,
                key: net::load_key(&key_path)?,
                display: a.parse("--display")?.unwrap_or(0),
                test,
                text: a.flag("--text"),
                dry_input: a.flag("--dry-input"),
                drop_permille: a.parse("--drop")?.unwrap_or(0),
                stats: a.flag("--stats"),
                fault: a.parse("--fault")?,
            };
            a.flag("--from-service");
            a.done()?;
            host::run(o)?;
        }
        "install" => {
            let display = a.parse("--display")?.unwrap_or(0);
            let allow = a.value("--allow")?;
            a.done()?;
            service::install(&key_path, display, allow)?;
        }
        "uninstall" => {
            a.done()?;
            service::uninstall()?;
        }
        "service" => service::run()?,
        "connect" => {
            let windowed = if let Some(i) = a.0.iter().position(|x| x == "--windowed") {
                a.0.remove(i);
                let s = a.0.get(i).and_then(|s| size(s));
                if s.is_some() {
                    a.0.remove(i);
                }
                Some(s.map_or((1600, 900), |(w, h)| (w as i32, h as i32)))
            } else {
                None
            };
            let hello = proto::Hello {
                fps: a.parse("--fps")?.unwrap_or_else(refresh_rate),
                kbps: a.parse::<u32>("--mbps")?.unwrap_or(80).clamp(1, 800) * 1000,
                detail: !a.flag("--plain-colour"),
                size: proto::MAX_DGRAM as u16,
                parts: !a.flag("--whole-frames"),
            };
            let mut o = client::Opts {
                peer: SocketAddr::from(([0, 0, 0, 0], 0)),
                name: String::new(),
                key: net::load_key(&key_path)?,
                hello,
                windowed,
                vsync: a.flag("--vsync"),
                stats: a.flag("--stats"),
                no_input: a.flag("--no-input"),
                no_clipboard: a.flag("--no-clipboard"),
                no_sound: a.flag("--no-sound"),
                diag: a.flag("--diag"),
                seconds: a.parse("--seconds")?,
                dump: a.value("--dump")?,
                background: a.flag("--background"),
                drop_permille: a.parse("--drop")?.unwrap_or(0),
            };
            if a.0.is_empty() {
                bail!("connect to which PC? Try: craftsec connect 192.168.1.20");
            }
            let host = a.0.remove(0);
            a.done()?;
            o.name = host.clone();
            o.peer = net::resolve(&host)?;
            client::run(o)?;
        }
        _ => bail!("there is no command \"{cmd}\"; `craftsec help` lists them"),
    }
    Ok(())
}
