//! Keeps the machine-wide data folder (`%ProgramData%\owndesk`) in the hands
//! of Administrators and SYSTEM, and nobody else.
//!
//! The folder holds the host's private key and the list of paired devices, so
//! whoever can write there controls the host. Two things make a plain "set the
//! permissions" not enough:
//!
//!   * Any account may create folders under `%ProgramData%`, and whoever
//!     creates a folder owns it. An owner can always rewrite the permissions,
//!     whatever they say. On Windows even an administrator's elevated program
//!     leaves the administrator's own account as owner, which that person's
//!     ordinary, unelevated programs share. So the owner is set too.
//!   * A folder that someone else made before the host was ever installed may
//!     already hold a key or a device list of their choosing. That folder is
//!     set aside, not adopted.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation,
    OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{BOOL, PCWSTR, PWSTR};

const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";
const REPARSE_POINT: u32 = 0x400;

/// Where a folder made by someone else went, if that happened in this run.
static SET_ASIDE: OnceLock<PathBuf> = OnceLock::new();

/// Set when a folder was set aside in this run, for the audit trail.
pub fn set_aside() -> Option<&'static Path> {
    SET_ASIDE.get().map(PathBuf::as_path)
}

/// Who a folder belongs to and who may use it. The host's is `HOST`; a test
/// adds its own account, since it runs without administrator rights and
/// could not otherwise look at what it made.
struct Keepers<'a> {
    owner: &'a str,
    also: Option<&'a str>,
    /// Ordinary users may read (but not change) what is inside.
    readable: bool,
}

const HOST: Keepers = Keepers { owner: ADMINISTRATORS, also: None, readable: false };
/// The folder the host publishes its status in, for the app to show.
const PUBLIC: Keepers = Keepers { owner: ADMINISTRATORS, also: None, readable: true };

impl Keepers<'_> {
    /// Full control for SYSTEM and Administrators, inherited by everything
    /// inside, and nothing inherited from `%ProgramData%`.
    fn entries(&self) -> Vec<String> {
        let mut entries = vec!["(A;OICI;FA;;;BA)".to_string(), "(A;OICI;FA;;;SY)".to_string()];
        entries.extend(self.also.map(|sid| format!("(A;OICI;FA;;;{sid})")));
        if self.readable {
            entries.push("(A;OICI;0x1200a9;;;BU)".to_string()); // Users: read and list
        }
        entries.sort_unstable();
        entries
    }

    fn wanted(&self) -> String {
        format!("O:{}D:P{}", self.owner, self.entries().concat())
    }
}

/// Makes sure `dir` exists and belongs to Administrators and SYSTEM alone.
/// Stops the program if that cannot be done: running with a key folder that
/// someone else controls would be worse than not running.
pub fn guard(dir: &Path) {
    if let Err(e) = guard_as(dir, &HOST, crate::service::exists()) {
        eprintln!("The data folder {} could not be made safe: {e:#}", dir.display());
        eprintln!("Remove or rename that folder from an administrator terminal, then try again.");
        std::process::exit(1);
    }
}

/// The same for the folder whose contents ordinary users may read. Nothing
/// in it is trusted, so one that somebody else made is always set aside.
pub fn guard_public(dir: &Path) -> Result<()> {
    guard_as(dir, &PUBLIC, false)
}

/// `in_use` says the service is already installed, so the folder's contents
/// are the host's own.
fn guard_as(dir: &Path, keepers: &Keepers, in_use: bool) -> Result<()> {
    let found = std::fs::symlink_metadata(dir).ok();
    if let Some(found) = &found {
        if found.file_attributes() & REPARSE_POINT != 0 {
            // A link planted where the folder should be: remove the link
            // itself, never follow it.
            std::fs::remove_dir(dir).or_else(|_| std::fs::remove_file(dir)).context("a link stands in its place and could not be removed")?;
        } else if matches!(describe(dir), Some(now) if is_exact(&now, keepers)) {
            return Ok(()); // the usual case
        } else if !in_use && !trusted_owner(dir, keepers) {
            let aside = dir.with_file_name(format!("owndesk.set-aside-{}", crate::store::now_secs()));
            std::fs::rename(dir, &aside).context("it was made by another account and could not be set aside")?;
            let _ = SET_ASIDE.set(aside);
        } else {
            return secure_in_place(dir, keepers);
        }
    }
    create(dir, keepers)
}

/// Creates the folder with its permissions already in place, so there is no
/// moment at which another account can drop a file into it.
fn create(dir: &Path, keepers: &Keepers) -> Result<()> {
    unsafe {
        let descriptor = Descriptor::parse(&keepers.wanted())?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: false.into(),
        };
        CreateDirectoryW(PCWSTR(wide(dir).as_ptr()), Some(&attributes)).context("could not create it")?;
    }
    match describe(dir) {
        Some(now) if is_exact(&now, keepers) => Ok(()),
        _ => bail!("it was created without the expected permissions"),
    }
}

/// An existing folder of the host's own: take ownership, replace the
/// permissions, and bring everything inside into line.
fn secure_in_place(dir: &Path, keepers: &Keepers) -> Result<()> {
    apply(dir, &keepers.wanted(), OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION)
        .context("its owner and permissions could not be set")?;
    let mut left = Vec::new();
    inside(dir, keepers.owner, &mut left);
    match describe(dir) {
        Some(now) if is_exact(&now, keepers) && left.is_empty() => Ok(()),
        Some(now) if is_exact(&now, keepers) => bail!("some items inside could not be secured: {}", left.join(", ")),
        _ => bail!("its permissions did not take"),
    }
}

/// Everything inside inherits from the folder and nothing else. Links are
/// removed, not followed: following one would change the permissions of
/// whatever it points at.
fn inside(dir: &Path, owner: &str, left: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        left.push(dir.display().to_string());
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(found) = std::fs::symlink_metadata(&path) else {
            left.push(path.display().to_string());
            continue;
        };
        if found.file_attributes() & REPARSE_POINT != 0 {
            if std::fs::remove_dir(&path).or_else(|_| std::fs::remove_file(&path)).is_err() {
                left.push(path.display().to_string());
            }
            continue;
        }
        let inherit = format!("O:{owner}D:");
        if apply(&path, &inherit, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION).is_err() {
            left.push(path.display().to_string());
        }
        if found.is_dir() {
            inside(&path, owner, left);
        }
    }
}

/// A folder's owner (as a SID) and its permissions (as SDDL, `D:…`).
struct Described {
    owner: String,
    dacl: String,
}

fn describe(path: &Path) -> Option<Described> {
    unsafe {
        let mut owner = PSID::default();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let what = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let status = GetNamedSecurityInfoW(PCWSTR(wide(path).as_ptr()), SE_FILE_OBJECT, what, Some(&mut owner), None, None, None, &mut descriptor);
        if status != ERROR_SUCCESS {
            return None;
        }
        let owner = sid_text(owner);
        let mut text = PWSTR::null();
        let dacl = ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut text, None)
            .ok()
            .and_then(|_| text.to_string().ok());
        free(text.0 as _);
        free(descriptor.0);
        Some(Described { owner: owner?, dacl: dacl? })
    }
}

/// Owned as wanted, cut off from the parent's permissions, and granting
/// exactly its keepers full control.
fn is_exact(now: &Described, keepers: &Keepers) -> bool {
    let Some(rest) = now.dacl.strip_prefix("D:") else { return false };
    let (flags, entries) = rest.split_at(rest.find('(').unwrap_or(rest.len()));
    let mut entries: Vec<&str> = entries.split_inclusive(')').collect();
    entries.sort_unstable();
    now.owner == keepers.owner && flags.contains('P') && entries == keepers.entries()
}

/// SYSTEM, Administrators, the wanted owner, or the account running this
/// (the administrator doing the install).
fn trusted_owner(dir: &Path, keepers: &Keepers) -> bool {
    let Some(now) = describe(dir) else { return false };
    now.owner == SYSTEM || now.owner == ADMINISTRATORS || now.owner == keepers.owner || me().is_some_and(|me| me == now.owner)
}

/// The SID of the account this program runs as.
fn me() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut buffer = vec![0u64; 32]; // aligned, and larger than any TOKEN_USER
        let mut used = 0u32;
        let got = GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr() as *mut _), (buffer.len() * 8) as u32, &mut used);
        let _ = CloseHandle(token);
        got.ok()?;
        sid_text((*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid)
    }
}

fn sid_text(sid: PSID) -> Option<String> {
    unsafe {
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut text).ok()?;
        let out = text.to_string().ok();
        free(text.0 as _);
        out
    }
}

/// A security descriptor made from SDDL, freed when dropped.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn parse(sddl: &str) -> Result<Descriptor> {
        let text: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(text.as_ptr()), SDDL_REVISION_1, &mut descriptor, None)? };
        Ok(Descriptor(descriptor))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        free(self.0.0);
    }
}

/// Sets the parts of `sddl` that `what` names on one file or folder.
fn apply(path: &Path, sddl: &str, what: OBJECT_SECURITY_INFORMATION) -> Result<()> {
    unsafe {
        let descriptor = Descriptor::parse(sddl)?;
        let mut owner = PSID::default();
        let mut defaulted = BOOL(0);
        GetSecurityDescriptorOwner(descriptor.0, &mut owner, &mut defaulted)?;
        let mut present = BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)?;
        let status = SetNamedSecurityInfoW(PCWSTR(wide(path).as_ptr()), SE_FILE_OBJECT, what, Some(owner), None, Some(dacl), None);
        if status != ERROR_SUCCESS {
            return Err(anyhow!("Windows error {}", status.0));
        }
        Ok(())
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn free(pointer: *mut core::ffi::c_void) {
    if !pointer.is_null() {
        unsafe { LocalFree(Some(HLOCAL(pointer))) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("owndesk-folder-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// An ordinary account may make itself the owner, and must be let in to
    /// look at the result, so the tests use it where the host uses
    /// Administrators alone.
    fn with_me<T>(run: impl FnOnce(&Keepers) -> T) -> T {
        let me = me().expect("this account's SID");
        run(&Keepers { owner: &me, also: Some(&me), readable: false })
    }

    #[test]
    fn a_new_folder_is_created_closed() {
        with_me(|keepers| {
            let dir = scratch("new");
            guard_as(&dir, keepers, false).unwrap();
            let now = describe(&dir).unwrap();
            assert!(is_exact(&now, keepers), "{} {}", now.owner, now.dacl);
            assert!(!now.dacl.contains(";BU)") && !now.dacl.contains(";WD)") && !now.dacl.contains("ID;"), "{}", now.dacl);
            // Nothing to do the second time.
            guard_as(&dir, keepers, false).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    #[test]
    fn an_open_folder_of_the_hosts_own_is_closed_and_its_contents_kept() {
        with_me(|keepers| {
            let dir = scratch("own");
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::write(dir.join("devices.json"), b"[]").unwrap();
            std::fs::write(dir.join("sub").join("note.txt"), b"x").unwrap();
            // A file that names Everyone outright, as a careless or hostile hand might leave it.
            apply(&dir.join("devices.json"), "D:P(A;;FA;;;WD)", DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION).unwrap();
            // A link to somewhere else, which must be removed and never followed.
            let elsewhere = scratch("own-elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let before = describe(&elsewhere).unwrap().dacl;
            let linked = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(dir.join("link")).arg(&elsewhere).output().unwrap();
            assert!(linked.status.success(), "could not make a junction for the test");

            assert!(!is_exact(&describe(&dir).unwrap(), keepers));
            guard_as(&dir, keepers, true).unwrap();

            assert!(is_exact(&describe(&dir).unwrap(), keepers));
            assert_eq!(std::fs::read(dir.join("devices.json")).unwrap(), b"[]");
            // Every entry inside is inherited ("ID"), with nothing of its own.
            for inner in ["devices.json", "sub", "sub/note.txt"] {
                let dacl = describe(&dir.join(inner)).unwrap().dacl;
                let entries: Vec<&str> = dacl.split_inclusive(')').filter(|e| e.contains('(')).collect();
                assert_eq!(entries.len(), keepers.entries().len(), "{inner}: {dacl}");
                assert!(entries.iter().all(|e| e.contains("ID;")), "{inner}: {dacl}");
                assert!(!dacl.contains(";WD)"), "{inner} still names Everyone: {dacl}");
            }
            assert!(!dir.join("link").exists());
            assert!(elsewhere.exists());
            assert_eq!(describe(&elsewhere).unwrap().dacl, before, "the link's target was touched");
            std::fs::remove_dir_all(&dir).unwrap();
            std::fs::remove_dir_all(&elsewhere).unwrap();
        });
    }

    #[test]
    fn a_readable_folder_lets_users_read_and_nothing_more() {
        let me = me().expect("this account's SID");
        let keepers = Keepers { owner: &me, also: Some(&me), readable: true };
        let dir = scratch("public");
        guard_as(&dir, &keepers, false).unwrap();
        let now = describe(&dir).unwrap();
        assert!(is_exact(&now, &keepers), "{}", now.dacl);
        assert!(now.dacl.contains("(A;OICI;0x1200a9;;;BU)"), "{}", now.dacl);
        assert!(!is_exact(&now, &Keepers { owner: &me, also: Some(&me), readable: false }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_known_owners_are_trusted_before_install() {
        let dir = scratch("made-here");
        std::fs::create_dir_all(&dir).unwrap();
        // This account made it, as the administrator doing an install would have.
        assert!(trusted_owner(&dir, &HOST));
        std::fs::remove_dir_all(&dir).unwrap();
        // Giving a folder to another account needs rights a test lacks, so the
        // rule is checked on its own: some other account is not on the list.
        let other = "S-1-5-21-1-2-3-1001";
        assert!(![SYSTEM, ADMINISTRATORS, HOST.owner].contains(&other) && me().as_deref() != Some(other));
    }

    /// Needs an administrator terminal (giving a folder to another account
    /// takes rights an ordinary one lacks):
    /// `cargo test --release -- --ignored a_folder_made_by_another_account`
    #[test]
    #[ignore]
    fn a_folder_made_by_another_account_is_set_aside_before_install() {
        let dir = scratch("foreign");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("devices.json"), b"planted").unwrap();
        // Local Service stands in for some other account on the PC.
        let given = std::process::Command::new("icacls").arg(&dir).args(["/setowner", "*S-1-5-19"]).output().unwrap();
        assert!(given.status.success(), "run this from an administrator terminal: {}", String::from_utf8_lossy(&given.stdout));
        assert_eq!(describe(&dir).unwrap().owner, "S-1-5-19");
        assert!(!trusted_owner(&dir, &HOST));

        // The service is installed, so the folder is the host's own: kept and closed.
        let kept = scratch("foreign-kept");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("devices.json"), b"mine").unwrap();
        guard_as(&kept, &HOST, true).unwrap();
        assert!(is_exact(&describe(&kept).unwrap(), &HOST));
        assert_eq!(std::fs::read(kept.join("devices.json")).unwrap(), b"mine");
        assert_eq!(describe(&kept.join("devices.json")).unwrap().owner, ADMINISTRATORS);

        // Not installed yet: the other account's folder is moved away whole.
        guard_as(&dir, &HOST, false).unwrap();
        let aside = set_aside().expect("the folder was set aside").to_path_buf();
        assert_eq!(std::fs::read(aside.join("devices.json")).unwrap(), b"planted");
        assert!(is_exact(&describe(&dir).unwrap(), &HOST));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the new folder starts empty");

        for left in [&dir, &kept, &aside] {
            std::fs::remove_dir_all(left).unwrap();
        }
    }

    #[test]
    fn exactness_is_strict() {
        let held = |owner: &str, dacl: &str| Described { owner: owner.into(), dacl: dacl.into() };
        assert_eq!(HOST.wanted(), "O:S-1-5-32-544D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)");
        assert!(is_exact(&held(ADMINISTRATORS, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"), &HOST));
        assert!(is_exact(&held(ADMINISTRATORS, "D:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"), &HOST));
        // Inheriting from the parent, an extra or missing account, or another owner all fail.
        assert!(!is_exact(&held(ADMINISTRATORS, "D:AI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"), &HOST));
        assert!(!is_exact(&held(ADMINISTRATORS, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)"), &HOST));
        assert!(!is_exact(&held(ADMINISTRATORS, "D:P(A;OICI;FA;;;SY)"), &HOST));
        assert!(!is_exact(&held("S-1-5-21-1-2-3-1001", "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"), &HOST));
    }
}
