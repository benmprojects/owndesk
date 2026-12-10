//! Two things a viewer can ask for that ordinary injected keys can't do:
//! locking the PC, and Ctrl+Alt+Del.
//!
//! Windows ignores an injected Win+L, and Ctrl+Alt+Del never reaches programs
//! at all: it is the "secure attention sequence", handled by Windows itself.
//! Both have a supported call instead.
//!
//! Ctrl+Alt+Del is only accepted from a service. The helper a viewer talks to
//! runs as LocalSystem too, but in the console session, and from there
//! Windows ignores the call. So the helper signals the service, over an event
//! that only LocalSystem can open, and the service makes the call.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HLOCAL, LocalFree, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, RRF_RT_REG_DWORD, RegCloseKey,
    RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::Threading::{CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject};
use windows::core::{PCWSTR, s, w};

/// Locks the PC, as Win+L does. Nothing happens if it is already locked.
pub fn lock() -> bool {
    unsafe { LockWorkStation().is_ok() }
}

/// The helper sets this event; the service waits on it.
const EVENT: PCWSTR = w!("Global\\owndesk-ctrl-alt-del");
/// LocalSystem alone may open the event, so no other program can use it to
/// bring up the Ctrl+Alt+Del screen.
const EVENT_ACCESS: PCWSTR = w!("D:P(A;;GA;;;SY)");

const POLICY_KEY: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
const POLICY_VALUE: PCWSTR = w!("SoftwareSASGeneration");
/// The bit of the policy that lets services send Ctrl+Alt+Del.
const SERVICES_MAY: u32 = 1;

const NO_SERVICE: &str = "Ctrl+Alt+Del needs OwnDesk installed as a service on the PC.";
const POLICY_REFUSES: &str =
    "This PC's policy doesn't let software send Ctrl+Alt+Del (\"Disable or enable software Secure Attention Sequence\").";

/// What the policy means for a Ctrl+Alt+Del sent by the service.
#[derive(Debug, PartialEq)]
enum Policy {
    /// Services may send it.
    Allowed,
    /// Somebody set the policy, and it leaves services out. Left alone.
    Refused,
    /// Never set. Windows then refuses services; see `send`.
    NotSet,
}

fn policy(value: Option<u32>) -> Policy {
    match value {
        Some(v) if v & SERVICES_MAY != 0 => Policy::Allowed,
        Some(_) => Policy::Refused,
        None => Policy::NotSet,
    }
}

unsafe fn read_policy() -> Option<u32> {
    unsafe {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        let found = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            POLICY_KEY,
            POLICY_VALUE,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        );
        (found == ERROR_SUCCESS).then_some(value)
    }
}

/// Sets the policy to "services", or takes it away again (`None`).
unsafe fn write_policy(value: Option<u32>) -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, POLICY_KEY, None, KEY_SET_VALUE | KEY_QUERY_VALUE, &mut key) != ERROR_SUCCESS {
            return false;
        }
        let done = match value {
            Some(v) => RegSetValueExW(key, POLICY_VALUE, None, REG_DWORD, Some(&v.to_le_bytes())),
            None => RegDeleteValueW(key, POLICY_VALUE),
        };
        let _ = RegCloseKey(key);
        done == ERROR_SUCCESS
    }
}

/// In the helper: asks the service to send Ctrl+Alt+Del to the PC's console.
/// That brings up the sign-in prompt on a PC that asks for it, and the
/// security screen (Lock, Switch user, Task Manager) when signed in.
pub fn ctrl_alt_del() -> Result<(), &'static str> {
    unsafe {
        // Said here, where the viewer can be told; the service checks again.
        if policy(read_policy()) == Policy::Refused {
            return Err(POLICY_REFUSES);
        }
        let event = OpenEventW(EVENT_MODIFY_STATE, false, EVENT).map_err(|_| NO_SERVICE)?;
        let set = SetEvent(event).is_ok();
        let _ = CloseHandle(event);
        if set { Ok(()) } else { Err(NO_SERVICE) }
    }
}

/// In the service: sends Ctrl+Alt+Del whenever the helper asks, until `stop`.
pub fn serve_ctrl_alt_del(stop: &AtomicBool, log: fn(&str)) {
    unsafe {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(EVENT_ACCESS, SDDL_REVISION_1, &mut descriptor, None).is_err() {
            log("Ctrl+Alt+Del is off: the event's access list couldn't be made");
            return;
        }
        let access = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let event = CreateEventW(Some(&access), false, false, EVENT);
        // An event of this name made by something else can't be trusted to
        // be closed to other programs: do without.
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        LocalFree(Some(HLOCAL(descriptor.0)));
        let event = match event {
            Ok(event) if !taken => event,
            Ok(event) => {
                let _ = CloseHandle(event);
                log("Ctrl+Alt+Del is off: another program holds the event's name");
                return;
            }
            Err(e) => {
                log(&format!("Ctrl+Alt+Del is off: {e}"));
                return;
            }
        };
        while !stop.load(Ordering::SeqCst) {
            if WaitForSingleObject(event, 500) == WAIT_OBJECT_0 {
                match send() {
                    Ok(()) => log("Ctrl+Alt+Del sent for a viewer"),
                    Err(why) => log(&format!("Ctrl+Alt+Del not sent: {why}")),
                }
            }
        }
        let _ = CloseHandle(event);
    }
}

/// Sends Ctrl+Alt+Del. Windows accepts this from a service only, and has a
/// policy for it, "Disable or enable software Secure Attention Sequence",
/// which by default leaves services out. If nobody has set that policy, it
/// is set to "services" for the moment of the call and taken away again two
/// seconds later. If somebody has set it and it leaves services out, it is
/// left as it is.
unsafe fn send() -> Result<(), &'static str> {
    unsafe {
        // From System32 only: this runs as LocalSystem, and must not pick up
        // a sas.dll left beside the program or on the search path.
        let library = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|_| "this Windows has no sas.dll")?;
        let Some(send_sas) = GetProcAddress(library, s!("SendSAS")) else {
            return Err("this Windows has no SendSAS");
        };
        let send_sas: unsafe extern "system" fn(i32) = std::mem::transmute(send_sas);
        match policy(read_policy()) {
            Policy::Allowed => send_sas(0),
            Policy::Refused => return Err(POLICY_REFUSES),
            Policy::NotSet => {
                if !write_policy(Some(SERVICES_MAY)) {
                    return Err("the policy couldn't be set");
                }
                send_sas(0);
                // Windows reads the policy when the request arrives, a moment
                // after the call returns.
                std::thread::sleep(Duration::from_secs(2));
                if read_policy() == Some(SERVICES_MAY) {
                    write_policy(None);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_somebody_set_is_respected() {
        assert_eq!(policy(None), Policy::NotSet);
        assert_eq!(policy(Some(0)), Policy::Refused); // "None"
        assert_eq!(policy(Some(1)), Policy::Allowed); // "Services"
        assert_eq!(policy(Some(2)), Policy::Refused); // "Ease of Access applications"
        assert_eq!(policy(Some(3)), Policy::Allowed); // both
    }
}
