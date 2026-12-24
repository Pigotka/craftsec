//! Optional Windows service. It keeps a host running as SYSTEM in whichever
//! session owns the screen, so the sign-in screen, the lock screen and UAC
//! prompts work too, also right after a reboot.

use crate::input::is_elevated;
use crate::net;
use anyhow::{bail, ensure, Context, Result};
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::*};
use std::time::Duration;
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;

const NAME: PCWSTR = w!("craftsec");

fn install_dir() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("ProgramFiles")?).join("craftsec"))
}

fn tool(cmd: &str, args: &[&str]) -> Result<()> {
    let exe = PathBuf::from(std::env::var("SystemRoot")?).join("System32").join(cmd);
    let o = Command::new(exe).args(args).output().with_context(|| format!("running {cmd}"))?;
    ensure!(o.status.success(), "{cmd}: {}", String::from_utf8_lossy(&o.stdout).trim());
    Ok(())
}

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

/// Who may connect, besides the local network: nothing, "anyone", or addresses.
fn allowed(s: &str) -> Result<String> {
    use std::net::Ipv4Addr;
    let s = s.trim();
    if s.is_empty() || s == "lan" {
        return Ok(String::new());
    }
    if s == "anyone" {
        return Ok(s.into());
    }
    let one = |a: &str| {
        let (ip, bits) = a.split_once('/').unwrap_or((a, "32"));
        let (ip, bits) = (ip.parse::<Ipv4Addr>().ok()?, bits.parse::<u32>().ok().filter(|b| (1..=32).contains(b))?);
        let net = Ipv4Addr::from(u32::from(ip) & u32::MAX << (32 - bits));
        Some(if bits == 32 { net.to_string() } else { format!("{net}/{bits}") })
    };
    let all: Option<Vec<String>> = s.split(',').map(|a| one(a.trim())).collect();
    Ok(all.context("--allow wants lan, anyone, or addresses such as 10.8.0.0/24,203.0.113.7")?.join(","))
}

fn allow_file() -> Result<PathBuf> {
    Ok(install_dir()?.join("allow.txt"))
}

/// As chosen at the last install, so that updates keep it.
fn saved() -> Result<String> {
    match std::fs::read_to_string(allow_file()?) {
        Ok(s) => allowed(&s),
        Err(_) => Ok(String::new()),
    }
}

fn firewall_scope(allow: &str) -> String {
    match allow {
        "" => "remoteip=localsubnet".into(),
        "anyone" => "remoteip=any".into(),
        a => format!("remoteip=localsubnet,{a}"),
    }
}

/// The same in words.
pub fn open_to() -> String {
    match saved().unwrap_or_default().as_str() {
        "" => "PCs on the local network".into(),
        "anyone" => "PCs anywhere, also on the internet".into(),
        a => format!("PCs on the local network and {}", a.replace(',', ", ")),
    }
}

fn manager() -> Result<Sc> {
    ensure!(is_elevated(), "this needs administrator rights: right-click Start, choose \"Windows PowerShell (Admin)\" and run it there");
    Ok(Sc(unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)? }))
}

/// Stops and deletes the service if it exists.
fn remove(m: &Sc) -> Result<()> {
    let Ok(s) = (unsafe { OpenServiceW(m.0, NAME, SERVICE_ALL_ACCESS) }) else { return Ok(()) };
    let s = Sc(s);
    let mut st = SERVICE_STATUS::default();
    unsafe {
        let _ = ControlService(s.0, SERVICE_CONTROL_STOP, &mut st);
        for _ in 0..50 {
            QueryServiceStatus(s.0, &mut st)?;
            if st.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        DeleteService(s.0)?;
    }
    drop(s);
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

pub fn install(key: &PathBuf, display: usize, allow: Option<String>) -> Result<()> {
    let allow = allow.map_or_else(saved, |a| allowed(&a))?;
    let m = manager()?;
    let k = net::load_key(key)?;
    remove(&m)?;
    // Program Files: other users must not be able to swap a SYSTEM program.
    let dir = install_dir()?;
    std::fs::create_dir_all(&dir)?;
    let (exe, dst_key) = (dir.join("craftsec.exe"), dir.join("craftsec.key"));
    let me = std::env::current_exe()?;
    if me != exe {
        std::fs::copy(&me, &exe).with_context(|| format!("copying to {}", exe.display()))?;
    }
    if *key != dst_key {
        let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(&dst_key, hex)?;
    }
    // Only SYSTEM and administrators may read the key.
    tool("icacls.exe", &[
        &dst_key.to_string_lossy(), "/inheritance:r", "/grant:r", "*S-1-5-18:F", "*S-1-5-32-544:F",
    ])?;
    std::fs::write(allow_file()?, &allow)?;
    let _ = tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", "name=craftsec"]);
    tool("netsh.exe", &[
        "advfirewall", "firewall", "add", "rule", "name=craftsec", "dir=in", "action=allow", "protocol=UDP",
        &format!("localport={}", crate::proto::DEFAULT_PORT), &firewall_scope(&allow),
        &format!("program={}", exe.display()),
    ])?;
    unsafe {
        let s = Sc(CreateServiceW(
            m.0, NAME, w!("craftsec remote desktop host"), SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START, SERVICE_ERROR_NORMAL,
            &HSTRING::from(format!("\"{}\" service --display {display}", exe.display())), None, None, None, None, None,
        )?);
        StartServiceW(s.0, None)?;
    }
    println!(
        "Done. This PC is now shared, also at the sign-in screen and after a restart.\n\nOn your main PC run:\n    craftsec connect {}\n{}\nOpen to {}. \"craftsec install --allow\" changes that.\n\"craftsec stop\" turns sharing off until the next restart, \"craftsec uninstall\" for good.\nProblems are logged in {}",
        crate::host::pc_name(),
        if allow.is_empty() { "" } else { "From elsewhere, use its VPN or public address instead of the name.\n" },
        open_to(),
        dir.join("host.log").display()
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    NotInstalled,
    Stopped,
    Running,
}

/// Works without administrator rights.
pub fn state() -> State {
    unsafe {
        let Ok(m) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else { return State::NotInstalled };
        let m = Sc(m);
        let Ok(s) = OpenServiceW(m.0, NAME, SERVICE_QUERY_STATUS) else { return State::NotInstalled };
        let s = Sc(s);
        let mut st = SERVICE_STATUS::default();
        match QueryServiceStatus(s.0, &mut st) {
            Ok(()) if st.dwCurrentState != SERVICE_STOPPED => State::Running,
            _ => State::Stopped,
        }
    }
}

/// True in the host process that the service itself started.
pub fn is_child() -> bool {
    std::env::args().any(|a| a == "--from-service")
}

/// Turns the installed service on or off.
pub fn switch(on: bool) -> Result<()> {
    let was = state();
    ensure!(was != State::NotInstalled, "sharing is not set up on this PC; `craftsec install` does that");
    if (was == State::Running) != on {
        let m = manager()?;
        unsafe {
            let s = Sc(OpenServiceW(m.0, NAME, SERVICE_ALL_ACCESS)?);
            if on {
                StartServiceW(s.0, None)?;
            } else {
                ControlService(s.0, SERVICE_CONTROL_STOP, &mut SERVICE_STATUS::default())?;
            }
        }
    }
    if on {
        println!("This PC is shared. On your main PC run:\n    craftsec connect {}", crate::host::pc_name());
    } else {
        println!("This PC is no longer shared. It will be again after a restart, or with \"craftsec start\".");
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let m = manager()?;
    remove(&m)?;
    let _ = tool("netsh.exe", &["advfirewall", "firewall", "delete", "rule", "name=craftsec"]);
    let _ = std::fs::remove_file(allow_file()?);
    println!("Sharing is off and the service is removed. You can delete {}", install_dir()?.display());
    Ok(())
}

static STOP: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicIsize = AtomicIsize::new(0);

/// Entry point used by the service manager.
pub fn run() -> Result<()> {
    let mut name: Vec<u16> = "craftsec\0".encode_utf16().collect();
    let t = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(t.as_ptr()) }.context("this command is only for the service manager")
}

fn report(state: SERVICE_STATUS_CURRENT_STATE) {
    let s = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        ..Default::default()
    };
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(STATUS.load(Relaxed) as *mut _), &s);
    }
}

unsafe extern "system" fn control(c: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    if c == SERVICE_CONTROL_STOP || c == SERVICE_CONTROL_SHUTDOWN {
        STOP.store(true, Relaxed);
        report(SERVICE_STOP_PENDING);
    }
    0
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let Ok(h) = RegisterServiceCtrlHandlerExW(NAME, Some(control), None) else { return };
    STATUS.store(h.0 as isize, Relaxed);
    report(SERVICE_RUNNING);
    let display = std::env::args().skip_while(|a| a != "--display").nth(1).unwrap_or("0".into());
    let mut child: Option<(HANDLE, u32)> = None;
    while !STOP.load(Relaxed) {
        // Changes when somebody signs in or out, or takes over with RDP.
        let sid = WTSGetActiveConsoleSessionId();
        if let Some((p, s)) = child {
            if s != sid || WaitForSingleObject(p, 0) == WAIT_OBJECT_0 {
                let _ = TerminateProcess(p, 0);
                let _ = CloseHandle(p);
                child = None;
            }
        }
        if child.is_none() && sid != u32::MAX {
            child = launch(sid, &display).ok().map(|p| (p, sid));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Some((p, _)) = child {
        let _ = TerminateProcess(p, 0);
    }
    report(SERVICE_STOPPED);
}

/// Starts `craftsec host` as SYSTEM inside the given session.
fn launch(sid: u32, display: &str) -> Result<HANDLE> {
    let exe = std::env::current_exe()?;
    let log = std::fs::File::create(exe.with_file_name("host.log"))?;
    let out = HANDLE(log.as_raw_handle());
    unsafe {
        SetHandleInformation(out, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)?;
        let (mut own, mut tok) = (HANDLE::default(), HANDLE::default());
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
        let dup = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut tok);
        let _ = CloseHandle(own);
        dup?;
        let r = SetTokenInformation(tok, TokenSessionId, &sid as *const _ as *const _, 4).and_then(|_| {
            let mut desk: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
            let mut cmd: Vec<u16> =
                format!("\"{}\" host --display {display} --from-service\0", exe.display()).encode_utf16().collect();
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desk.as_mut_ptr()),
                dwFlags: STARTF_USESTDHANDLES,
                hStdOutput: out,
                hStdError: out,
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            CreateProcessAsUserW(
                Some(tok), None, Some(PWSTR(cmd.as_mut_ptr())), None, None, true, CREATE_NO_WINDOW, None, None, &si,
                &mut pi,
            )?;
            let _ = CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        });
        let _ = CloseHandle(tok);
        match r {
            Ok(p) => Ok(p),
            Err(e) => bail!("starting the host in session {sid}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firewall_takes_only_what_was_meant() {
        for (given, scope) in [
            ("lan", "remoteip=localsubnet"),
            ("", "remoteip=localsubnet"),
            ("anyone", "remoteip=any"),
            ("10.8.0.2/24", "remoteip=localsubnet,10.8.0.0/24"),
            ("100.64.0.0/10, 203.0.113.7", "remoteip=localsubnet,100.64.0.0/10,203.0.113.7"),
        ] {
            let a = allowed(given).unwrap();
            assert_eq!(firewall_scope(&a), scope);
            assert_eq!(allowed(&a).unwrap(), a, "changes when saved and read again");
        }
        for bad in ["any", "0.0.0.0/0", "10.8.0.0/33", "10.8.0", "home.example.com", "10.0.0.1,", "1.2.3.4 action=allow"] {
            assert!(allowed(bad).is_err(), "{bad}");
        }
    }
}
