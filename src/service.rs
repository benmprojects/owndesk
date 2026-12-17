//! A Windows service that runs the full-desktop host as LocalSystem in the
//! console session, so it keeps working when the PC is locked and a person at
//! the viewer can sign in by typing their own password at the lock screen.
//!
//! How it fits together:
//!   * The service itself (running as LocalSystem) does no capturing. It
//!     watches session changes and keeps one **helper** process alive in the
//!     active console session.
//!   * The helper is this same program in `desktop` mode, launched with a
//!     LocalSystem token moved into the console session. Running there — and
//!     following the input desktop — is what lets it reach the secure sign-in
//!     desktop, which an ordinary program cannot.
//!   * The helper serves the viewer and relays the viewer's **live** input. No
//!     password is stored, captured or replayed; the person types their own.
//!   * While someone is signed in, the service also keeps a **window helper**
//!     running as that person (`window-helper` mode). Streaming one app window
//!     needs Windows.Graphics.Capture, which works in the user's own context,
//!     not as LocalSystem. It listens on localhost only; the main helper lists
//!     its windows and hands window sessions to it, so the viewer still uses
//!     one address. The two helpers share a random internal key made when the
//!     service starts; viewers never see it. Viewers sign in to the main helper
//!     as paired devices (see `auth.rs`).
//!
//! Installing and removing the service needs administrator rights.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, STILL_ACTIVE, SetHandleInformation};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TokenPrimary, TokenSessionId,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Services::{
    CloseServiceHandle, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    ControlService, QueryServiceStatus, ENUM_SERVICE_TYPE, SC_MANAGER_ALL_ACCESS,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS,
    SERVICE_AUTO_START, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_ERROR_NORMAL,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
    TerminateProcess, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, NORMAL_PRIORITY_CLASS,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT};
use windows::core::{PCWSTR, PWSTR};

const SERVICE_NAME: &str = "owndesk";
const DISPLAY_NAME: &str = "OwnDesk remote host";
/// The port the helper serves the viewer on.
pub const HELPER_PORT: u16 = 8080;
/// The localhost-only port the window helper listens on.
pub const WINDOW_HELPER_PORT: u16 = 18080;
/// Stands on a helper's command line where its internal key used to be: the
/// key itself arrives on the helper's standard input.
pub const KEY_ON_STDIN: &str = "-";
/// How often to try starting the window helper while nobody is signed in.
const WINDOW_HELPER_RETRY: Duration = Duration::from_secs(5);
/// How often the window helper is asked whether it still answers, how long it
/// gets, and how many times in a row it may fail before it is replaced.
const HEALTH_EVERY: Duration = Duration::from_secs(15);
const HEALTH_LIMIT: Duration = Duration::from_secs(5);
const HEALTH_STRIKES: u32 = 3;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `%ProgramData%\owndesk\service.log`.
fn log_path() -> PathBuf {
    let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
    PathBuf::from(base).join("owndesk").join("service.log")
}

/// Appends a line to `%ProgramData%\owndesk\service.log`. A Windows service
/// has no console, so this is how the service path reports what it is doing.
fn log(msg: &str) {
    use std::io::Write;
    // Only into the folder `store::data_dir` made: creating it here would
    // skip the permissions it is created with.
    let path = log_path();
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "[{now}] {msg}");
    }
}


// ── install / uninstall (administrator) ─────────────────────────────────────

/// Installs and starts the service. Also creates the machine-wide data folder
/// and host identity, registers the audit event source and adds a firewall
/// rule that admits only local-network and Tailscale addresses.
pub fn install() -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    // Creates the data folder closed to everyone but Administrators and
    // SYSTEM, or closes one that predates this version (see `folder.rs`).
    crate::store::data_dir();
    if let Some(aside) = crate::folder::set_aside() {
        let note = format!("the data folder had been made by another account before this install; it was set aside as {} and a new one made", aside.display());
        println!("Note: {note}.");
        crate::audit::record(crate::audit::Event::Changed, &note);
    }
    crate::tls::identity().context("could not create the host identity")?;
    // The old shared access key is no longer used.
    let _ = std::fs::remove_file(crate::store::data_dir().join("key"));
    crate::audit::register_source();
    let _ = firewall_rule(false);
    firewall_rule(true).context("could not add the firewall rule")?;

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("could not open the service manager (run as administrator)")?;

        let binary = wide(&format!("\"{exe}\" service"));
        let name = wide(SERVICE_NAME);
        let display = wide(DISPLAY_NAME);

        let service = CreateServiceW(
            scm,
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_ALL_ACCESS,
            ENUM_SERVICE_TYPE(SERVICE_WIN32_OWN_PROCESS.0),
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(binary.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(), // LocalSystem
            PCWSTR::null(),
        );
        let service = match service {
            Ok(handle) => handle,
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                // 1073 = ERROR_SERVICE_EXISTS.
                if e.code().0 as u32 & 0xFFFF == 1073 {
                    bail!("the OwnDesk service is already installed; uninstall it first");
                }
                return Err(e).context("could not create the service");
            }
        };

        let start = StartServiceW(service, None);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
        start.context("the service was installed but did not start")?;
    }
    Ok(())
}

/// Adds (or removes) the inbound firewall rule for this exe: TCP and UDP
/// (WebRTC), from the local subnet and Tailscale's range only.
fn firewall_rule(add: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new("netsh");
    command.args(["advfirewall", "firewall"]);
    if add {
        command.args(["add", "rule", "name=owndesk", "dir=in", "action=allow", "enable=yes"]);
        command.arg(format!("program={}", exe.display()));
        command.arg("remoteip=LocalSubnet,100.64.0.0/10,fd7a:115c:a1e0::/48");
    } else {
        command.args(["delete", "rule", "name=owndesk"]);
    }
    let output = command.output()?;
    if add && !output.status.success() {
        bail!("netsh: {}", String::from_utf8_lossy(&output.stdout).trim());
    }
    Ok(())
}

/// Whether the service is installed (needs no special rights).
pub fn exists() -> bool {
    use windows::Win32::System::Services::{SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS};
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else { return false };
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_STATUS);
        let found = service.is_ok();
        if let Ok(service) = service {
            let _ = CloseServiceHandle(service);
        }
        let _ = CloseServiceHandle(scm);
        found
    }
}

/// Removes the service without stopping it first: for the service to remove
/// itself. Windows deletes it once this process has ended.
pub fn delete() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS).context("could not open the service manager")?;
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS).context("the OwnDesk service is not installed")?;
        let result = DeleteService(service);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
        result.context("could not delete the service")?;
    }
    let _ = firewall_rule(false);
    Ok(())
}

/// Stops and removes the service.
pub fn uninstall() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("could not open the service manager (run as administrator)")?;
        let name = wide(SERVICE_NAME);
        let service = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS)
            .context("the OwnDesk service is not installed")?;

        let mut status = SERVICE_STATUS::default();
        // Give it a moment to stop before deleting. A company-locked service
        // accepts the stop only once the lock is opened with the admin PIN,
        // which it notices within a second or so, so ask again a few times.
        for i in 0..30 {
            if i % 5 == 0 {
                let _ = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
            }
            if QueryServiceStatus(service, &mut status).is_ok()
                && status.dwCurrentState == SERVICE_STOPPED
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let result = DeleteService(service);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
        result.context("could not delete the service")?;
    }
    let _ = firewall_rule(false);
    Ok(())
}

// ── service runtime (LocalSystem) ───────────────────────────────────────────

static STOP: AtomicBool = AtomicBool::new(false);
static SESSION_DIRTY: AtomicBool = AtomicBool::new(true);
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);

/// Entry point for the `service` subcommand: hands control to the SCM, which
/// calls `service_main`.
pub fn run() -> Result<()> {
    let name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_ptr() as *mut u16),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())
            .context("not started by the service manager")?;
    }
    Ok(())
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    // Log the exact location and message of any panic (the hook runs before the
    // stack unwinds, so it still has the panic site).
    std::panic::set_hook(Box::new(|info| log(&format!("PANIC: {info}"))));
    unsafe {
        log("service_main entered");
        let name = wide(SERVICE_NAME);
        let handle = match RegisterServiceCtrlHandlerExW(
            PCWSTR(name.as_ptr()),
            Some(control_handler),
            None,
        ) {
            Ok(handle) => handle,
            Err(e) => {
                log(&format!("RegisterServiceCtrlHandlerExW failed: {e}"));
                return;
            }
        };
        STATUS_HANDLE.store(handle.0 as isize, Ordering::SeqCst);

        report_status(SERVICE_START_PENDING, 0, 3000);
        // The company lock: a fresh start shuts its settings again, notes a
        // stop that wasn't one, and keeps Windows restarting the service if
        // it is ended.
        crate::lock::clear_session();
        note_unclean_stop();
        if let Err(e) = ensure_recovery() {
            log(&format!("could not set the service to restart if it is ended: {e:#}"));
        }
        let stoppable = may_stop();
        STOPPABLE.store(stoppable, Ordering::SeqCst);
        report_status(SERVICE_RUNNING, accepted(stoppable), 0);
        log("reported RUNNING; entering service loop");

        // A panic must never cross this `extern "system"` boundary — that aborts
        // the whole process (SCM then logs event 7034). Catch it, log it, and
        // stop cleanly instead.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(service_loop));
        if let Err(panic) = result {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            log(&format!("service loop PANICKED: {message}"));
        }

        log("service loop exited; reporting STOPPED");
        note_clean_stop();
        report_status(SERVICE_STOPPED, 0, 0);
    }
}

unsafe extern "system" fn control_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP => {
            // Windows only sends a stop the service said it accepts, but the
            // lock may have shut in between: refuse it then.
            if !may_stop() {
                log("company lock: a request to stop the service was refused");
                return 120; // ERROR_CALL_NOT_IMPLEMENTED
            }
            STOP.store(true, Ordering::SeqCst);
            unsafe { report_status(SERVICE_STOP_PENDING, 0, 3000) };
        }
        // Windows is shutting down or restarting: always stop, cleanly, so
        // the next start doesn't take it for the service having been ended.
        SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::SeqCst);
            unsafe { report_status(SERVICE_STOP_PENDING, 0, 3000) };
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            // Only a console connect or disconnect changes which session the
            // helper must run in. Lock and unlock keep the same session — the
            // helper follows the input desktop to the lock screen by itself —
            // so relaunching on those would needlessly drop the viewer's
            // connection at exactly the moment it is needed.
            if event_type == WTS_CONSOLE_CONNECT || event_type == WTS_CONSOLE_DISCONNECT {
                log(&format!("console session change (event {event_type}); will relaunch helper"));
                SESSION_DIRTY.store(true, Ordering::SeqCst);
            }
        }
        _ => {}
    }
    0 // NO_ERROR
}

unsafe fn report_status(state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, wait_hint: u32) {
    let handle = SERVICE_STATUS_HANDLE(STATUS_HANDLE.load(Ordering::SeqCst) as *mut c_void);
    if handle.0.is_null() {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: ENUM_SERVICE_TYPE(SERVICE_WIN32_OWN_PROCESS.0),
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint,
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

// ── the company lock (see lock.rs) ──────────────────────────────────────────
//
// While this PC is company-locked the service holds on for IT as well as an
// ordinary program can against the PC's own administrators:
//   * it refuses to be stopped (Windows greys out Stop, and `sc stop` fails)
//     until the lock is opened with the admin PIN or removed;
//   * Windows restarts it if it is ended anyway (set on itself at start, so
//     installs from before this version get it too, and kept that way);
//   * if it is set not to start with Windows, it sets that back;
//   * a stop that wasn't one (ended, or the PC lost power) goes in the log.
// An administrator can still get past all of that (disable and end it in the
// same half minute, or delete its files); the log and the PC dropping offline
// are what IT sees then.

/// Whether the service has told Windows it may be stopped.
static STOPPABLE: AtomicBool = AtomicBool::new(true);
/// Set just before the service's own update restart (appctl), which may stop
/// it even while the PC is company-locked.
static SELF_RESTART: AtomicBool = AtomicBool::new(false);

/// The service may be stopped while the company lock is off or opened with
/// the admin PIN, and for its own update restart.
fn may_stop() -> bool {
    SELF_RESTART.load(Ordering::SeqCst) || crate::lock::open()
}

/// What the service tells Windows it accepts.
fn accepted(stoppable: bool) -> u32 {
    SERVICE_ACCEPT_SESSIONCHANGE | SERVICE_ACCEPT_SHUTDOWN | if stoppable { SERVICE_ACCEPT_STOP } else { 0 }
}

/// Tells Windows again what the service accepts, if the lock has changed it.
fn refresh_stoppable() {
    let want = may_stop();
    if STOPPABLE.swap(want, Ordering::SeqCst) != want {
        unsafe { report_status(SERVICE_RUNNING, accepted(want), 0) };
        log(if want { "company lock: the service may be stopped again" } else { "company lock: the service now refuses to be stopped" });
    }
}

/// For the update restart: lets that one stop through.
pub fn allow_stop_for_restart() {
    SELF_RESTART.store(true, Ordering::SeqCst);
    STOPPABLE.store(true, Ordering::SeqCst);
    unsafe { report_status(SERVICE_RUNNING, accepted(true), 0) };
}

/// Present while the service runs; removed when it stops cleanly.
fn running_marker() -> PathBuf {
    crate::store::data_dir().join("service-running")
}

/// At start: a marker left from last time means the service didn't stop
/// cleanly. On a company-locked PC that is worth a line in the log.
fn note_unclean_stop() {
    let marker = running_marker();
    if marker.exists() && crate::lock::locked() {
        crate::audit::record(
            crate::audit::Event::Changed,
            "the OwnDesk host service stopped without shutting down while this PC is company-locked (it was ended, or the PC lost power); it has started again",
        );
    }
    let _ = crate::store::write_atomic(&marker, b"");
}

fn note_clean_stop() {
    let _ = std::fs::remove_file(running_marker());
}

/// Has Windows restart the service if it ends without being stopped (ended,
/// or a crash): after 5 s, 5 s, then 30 s, counting afresh each day.
fn ensure_recovery() -> Result<()> {
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, SC_ACTION, SC_ACTION_RESTART, SC_MANAGER_CONNECT, SERVICE_CHANGE_CONFIG,
        SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_FAILURE_ACTIONSW, SERVICE_START,
    };
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).context("could not open the service manager")?;
        let name = wide(SERVICE_NAME);
        // Restart actions need the right to start the service as well as to
        // change it: without SERVICE_START Windows refuses them (access denied).
        let service = match OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_CHANGE_CONFIG | SERVICE_START) {
            Ok(service) => service,
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                return Err(e).context("could not open the OwnDesk service");
            }
        };
        let mut actions = [
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30_000 },
        ];
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        let set = ChangeServiceConfig2W(service, SERVICE_CONFIG_FAILURE_ACTIONS, Some(&failure as *const _ as *const c_void));
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
        set.context("could not set the restart actions")?;
    }
    Ok(())
}

/// While company-locked: if someone has set the service not to start with
/// Windows, sets it back and says so in the log.
fn keep_automatic() {
    use windows::Win32::System::Services::{
        ChangeServiceConfigW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW, SC_MANAGER_CONNECT, SERVICE_CHANGE_CONFIG,
        SERVICE_ERROR, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG,
    };
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else { return };
        let name = wide(SERVICE_NAME);
        let Ok(service) = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_CONFIG | SERVICE_CHANGE_CONFIG) else {
            let _ = CloseServiceHandle(scm);
            return;
        };
        // Room for the structure and its strings; u64s keep it aligned.
        let mut buffer = vec![0u64; 1024];
        let config = buffer.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
        let mut needed = 0u32;
        let queried = QueryServiceConfigW(service, Some(config), (buffer.len() * 8) as u32, &mut needed).is_ok();
        if queried && (*config).dwStartType != SERVICE_AUTO_START {
            let fixed = ChangeServiceConfigW(
                service,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_AUTO_START,
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                PCWSTR::null(),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            );
            let note = if fixed.is_ok() {
                "the OwnDesk host service had been set not to start with Windows while this PC is company-locked; it was set back to start automatically"
            } else {
                "the OwnDesk host service has been set not to start with Windows while this PC is company-locked, and could not be set back"
            };
            log(note);
            crate::audit::record(crate::audit::Event::Changed, note);
        }
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
    }
}

/// Whether whatever listens on `port` of this PC answers a web request at all
/// (any answer will do, so no key is needed). A stuck helper still accepts the
/// connection, because Windows does that for it, but never says anything.
fn answers(port: u16, limit: Duration) -> bool {
    use std::io::{Read, Write};
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&address, limit) else { return false };
    let _ = stream.set_read_timeout(Some(limit));
    let _ = stream.set_write_timeout(Some(limit));
    let asked = stream.write_all(b"GET /api/health HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n");
    asked.is_ok() && stream.read(&mut [0u8; 16]).is_ok_and(|n| n > 0)
}

/// Follows whether the window helper answers, asking on a thread of its own so
/// the service never waits for it.
struct Health {
    asking: Option<std::thread::JoinHandle<bool>>,
    next: Instant,
    strikes: u32,
}

impl Health {
    fn new() -> Health {
        Health { asking: None, next: Instant::now() + HEALTH_EVERY, strikes: 0 }
    }

    /// Called every turn of the service's loop. True when the helper has
    /// stopped answering and should be replaced.
    fn stuck(&mut self) -> bool {
        if self.asking.as_ref().is_some_and(|asking| asking.is_finished()) {
            let answered = self.asking.take().is_some_and(|asking| asking.join().unwrap_or(false));
            self.note(answered);
            self.next = Instant::now() + HEALTH_EVERY;
        } else if self.asking.is_none() && Instant::now() >= self.next {
            self.asking = std::thread::Builder::new().spawn(|| answers(WINDOW_HELPER_PORT, HEALTH_LIMIT)).ok();
        }
        self.strikes >= HEALTH_STRIKES
    }

    fn note(&mut self, answered: bool) {
        self.strikes = if answered { 0 } else { self.strikes + 1 };
    }
}

/// Keeps one helper process alive in the active console session, relaunching it
/// when the session or its desktop changes, and a window helper alive as the
/// signed-in user whenever there is one.
fn service_loop() {
    let mut helper: Option<(PROCESS_INFORMATION, u32)> = None; // (process, session id)
    let mut window_helper: Option<(PROCESS_INFORMATION, u32)> = None;
    let mut next_window_try = Instant::now();
    let mut window_health = Health::new();
    let mut last_window_error: Option<String> = None;
    // Shared by the two helpers only; see the module notes.
    let internal_key = crate::generate_key();
    // Follows the app's copy of this program, if the app looks after this host.
    let mut upkeep = crate::appctl::Upkeep::new();
    // Ctrl+Alt+Del for a viewer: Windows takes it from the service only.
    let sas = std::thread::spawn(|| crate::keys::serve_ctrl_alt_del(&STOP, log));
    // The company lock's own upkeep, every half minute (see below).
    let mut next_lock_check = Instant::now();

    while !STOP.load(Ordering::SeqCst) {
        // Whether Windows may stop the service follows the company lock.
        refresh_stoppable();
        if Instant::now() >= next_lock_check {
            next_lock_check = Instant::now() + Duration::from_secs(30);
            if crate::lock::locked() {
                keep_automatic();
                if let Err(e) = ensure_recovery() {
                    log(&format!("could not keep the service restarting if it is ended: {e:#}"));
                }
            }
        }

        match upkeep.tick(&|line| log(line)) {
            crate::appctl::Outcome::Nothing => {}
            // The restart arrives as an ordinary stop request.
            crate::appctl::Outcome::Restarting => log("waiting to be restarted with the new version"),
            crate::appctl::Outcome::Removed => STOP.store(true, Ordering::SeqCst),
        }

        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let have_console = session != 0xFFFF_FFFF;

        let dirty = SESSION_DIRTY.swap(false, Ordering::SeqCst);
        let helper_dead = helper.as_ref().is_some_and(|(pi, _)| !unsafe { is_running(pi.hProcess) });
        let session_moved = helper.as_ref().is_some_and(|(_, sid)| *sid != session);

        // The window helper: restart it with the session, and keep trying to
        // start it while nobody is signed in (it needs a signed-in user).
        let window_dead = window_helper.as_ref().is_some_and(|(pi, _)| !unsafe { is_running(pi.hProcess) });
        let window_moved = window_helper.as_ref().is_some_and(|(_, sid)| *sid != session);
        // Running but no longer answering is as good as dead: every device
        // that connects would wait for it.
        let window_stuck = window_helper.is_some() && window_health.stuck();
        if window_stuck && !window_dead {
            log("the window helper stopped answering; replacing it");
        }
        if dirty || window_dead || window_moved || window_stuck {
            if let Some((pi, _)) = window_helper.take() {
                unsafe { stop_process(&pi) };
            }
            next_window_try = Instant::now();
        }
        if window_helper.is_none() && have_console && Instant::now() >= next_window_try {
            match unsafe { launch_as_signed_in_user(session, &internal_key) } {
                Ok(pi) => {
                    log(&format!("window helper launched in session {session}, pid {}", pi.dwProcessId));
                    window_helper = Some((pi, session));
                    window_health = Health::new();
                    last_window_error = None;
                }
                Err(e) => {
                    // Usually "nobody is signed in": log it once, not every retry.
                    let message = format!("{e:#}");
                    if last_window_error.as_deref() != Some(message.as_str()) {
                        log(&format!("window helper not started for session {session}: {message}"));
                    }
                    last_window_error = Some(message);
                    next_window_try = Instant::now() + WINDOW_HELPER_RETRY;
                }
            }
        }

        if dirty || helper_dead || session_moved {
            if let Some((pi, _)) = helper.take() {
                unsafe { stop_process(&pi) };
            }
            if have_console {
                match unsafe { launch_in_console_session(session, &internal_key) } {
                    Ok(pi) => {
                        log(&format!("helper launched in session {session}, pid {}", pi.dwProcessId));
                        helper = Some((pi, session));
                    }
                    Err(e) => {
                        log(&format!("helper launch failed for session {session}: {e:#}"));
                        SESSION_DIRTY.store(true, Ordering::SeqCst); // retry next tick
                    }
                }
            } else {
                log("no active console session yet");
            }
        }

        std::thread::sleep(Duration::from_millis(1000));
    }

    if let Some((pi, _)) = helper.take() {
        unsafe { stop_process(&pi) };
    }
    if let Some((pi, _)) = window_helper.take() {
        unsafe { stop_process(&pi) };
    }
    let _ = sas.join();
}

unsafe fn is_running(process: HANDLE) -> bool {
    unsafe {
        let mut code = 0u32;
        GetExitCodeProcess(process, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32
    }
}

unsafe fn stop_process(pi: &PROCESS_INFORMATION) {
    unsafe {
        let _ = TerminateProcess(pi.hProcess, 0);
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
    }
}

/// Launches the window helper (`owndesk window-helper <port> -`, key on stdin)
/// as the person signed in to `session`, with their ordinary (non-elevated)
/// rights. Fails while nobody is signed in.
unsafe fn launch_as_signed_in_user(session: u32, internal_key: &str) -> Result<PROCESS_INFORMATION> {
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(session, &mut token).context("nobody is signed in")?;
        let exe = std::env::current_exe()?;
        let command = format!("\"{}\" window-helper {WINDOW_HELPER_PORT} {KEY_ON_STDIN}", exe.to_string_lossy());
        let result = create_process(token, &command, internal_key);
        let _ = CloseHandle(token);
        result.context("could not start the window helper")
    }
}

/// Starts `command` with `token` on the session's normal desktop, with that
/// token's own environment, and no window.
/// Starts a helper. Its internal key goes down a pipe to its standard input,
/// not onto its command line: command lines are visible to other programs
/// running as the same person, and process logging records them.
unsafe fn create_process(token: HANDLE, command: &str, internal_key: &str) -> Result<PROCESS_INFORMATION> {
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    unsafe {
        let (reader, mut writer) = std::io::pipe().context("could not make a pipe for the helper")?;
        // The helper inherits the reading end only (std makes neither
        // inheritable, nor any other handle this service holds).
        let reading = HANDLE(reader.as_raw_handle());
        SetHandleInformation(reading, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT).context("could not share the pipe with the helper")?;
        let mut environment: *mut c_void = std::ptr::null_mut();
        let have_env = CreateEnvironmentBlock(&mut environment, Some(token), false).is_ok();
        let mut command = wide(command);
        let mut desktop = wide(r"WinSta0\Default");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: reading,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        let created = CreateProcessAsUserW(
            Some(token),
            PCWSTR::null(),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true, // for the pipe
            NORMAL_PRIORITY_CLASS | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            if have_env { Some(environment) } else { None },
            PCWSTR::null(),
            &startup,
            &mut info,
        );
        if have_env {
            let _ = DestroyEnvironmentBlock(environment);
        }
        created?;
        drop(reader); // the helper has its own copy now
        // One short line: it fits in the pipe whether or not the helper has
        // started reading.
        if let Err(e) = writeln!(writer, "{internal_key}") {
            stop_process(&info);
            return Err(e).context("could not hand the helper its key");
        }
        Ok(info)
    }
}

/// Launches the helper (`owndesk desktop <port> -`, key on stdin) as
/// LocalSystem inside the given console session, so it can reach that
/// session's desktops.
unsafe fn launch_in_console_session(session: u32, internal_key: &str) -> Result<PROCESS_INFORMATION> {
    unsafe {
        log(&format!("launch: start for session {session}"));
        // Start from this service's own LocalSystem token.
        let mut process_token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            &mut process_token,
        )
        .context("could not open the service token")?;

        let mut token = HANDLE::default();
        let dup = DuplicateTokenEx(
            process_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut token,
        );
        let _ = CloseHandle(process_token);
        dup.context("could not duplicate the service token")?;

        // Move the token into the console session so the helper runs there.
        let result = SetTokenInformation(
            token,
            TokenSessionId,
            &session as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
        if let Err(e) = result {
            let _ = CloseHandle(token);
            return Err(e).context("could not place the helper in the console session");
        }

        let exe = std::env::current_exe()?;
        let command = format!("\"{}\" desktop {HELPER_PORT} {KEY_ON_STDIN}", exe.to_string_lossy());
        log("launch: calling CreateProcessAsUserW");
        let result = create_process(token, &command, internal_key);
        let _ = CloseHandle(token);
        result.context("could not start the helper in the console session")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stuck helper: Windows accepts the connection, nothing ever answers.
    #[test]
    fn a_helper_that_never_answers_is_noticed() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(!answers(silent.local_addr().unwrap().port(), Duration::from_millis(300)));
    }

    #[test]
    fn any_answer_means_the_helper_is_well() {
        use std::io::{Read, Write};
        let helper = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = helper.local_addr().unwrap().port();
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = helper.accept().unwrap();
            let _ = stream.read(&mut [0u8; 512]);
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n");
        });
        assert!(answers(port, Duration::from_secs(5)));
        serving.join().unwrap();
    }

    #[test]
    fn only_failures_in_a_row_replace_the_helper() {
        let mut health = Health::new();
        health.note(false);
        health.note(false);
        assert!(!health.stuck());
        health.note(true);
        health.note(false);
        health.note(false);
        assert!(!health.stuck(), "an answer in between starts the count again");
        health.note(false);
        assert!(health.stuck());
    }

    /// Starts a real window helper the way the service does (as this account
    /// instead of the signed-in user) and checks that the key reached it down
    /// the pipe, and is nowhere on its command line. Needs the built program,
    /// so it is run on request: `cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn a_helper_gets_its_key_on_standard_input_not_its_command_line() {
        use std::io::{Read, Write};
        let exe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("release").join("owndesk.exe");
        assert!(exe.exists(), "build the host first: cargo build --release");
        let port = 18197;
        let key = "pipe-test-key-0123456789";
        let command = format!("\"{}\" window-helper {port} {KEY_ON_STDIN}", exe.display());
        assert!(!command.contains(key));

        let helper = unsafe {
            let mut mine = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut mine).unwrap();
            let mut primary = HANDLE::default();
            DuplicateTokenEx(mine, TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut primary).unwrap();
            let started = create_process(primary, &command, key);
            let _ = CloseHandle(primary);
            let _ = CloseHandle(mine);
            started.expect("the helper started")
        };

        let ask = |with: &str| -> Option<String> {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
            stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
            write!(stream, "GET /api/windows HTTP/1.1\r\nhost: 127.0.0.1\r\nx-owndesk-key: {with}\r\nconnection: close\r\n\r\n").ok()?;
            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply);
            reply.lines().next().map(str::to_string)
        };
        let mut right = None;
        for _ in 0..50 {
            right = ask(key);
            if right.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let wrong = ask("some-other-key-0123456789");
        unsafe { stop_process(&helper) };
        assert_eq!(right.as_deref(), Some("HTTP/1.1 200 OK"), "the key sent down the pipe is the helper's key");
        assert_eq!(wrong.as_deref(), Some("HTTP/1.1 401 Unauthorized"));
    }
}
