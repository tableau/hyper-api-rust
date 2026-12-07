// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Windows half of [`super`]: explicit, protected, owner-only DACLs.
//!
//! The descriptor helper and the SID lookup are the ones the control pipe
//! already uses ([`super::super::control::platform`]); this module only adds
//! the file-system plumbing around them.
//!
//! # The DACLs
//!
//! * Directories: `D:P(A;OICI;FA;;;<current user>)(A;OICI;FA;;;SY)`
//! * Files: `D:P(A;;FA;;;<current user>)(A;;FA;;;SY)`
//!
//! `D:P` is a *protected* DACL: the parent's ACEs are not inherited, so a state
//! directory placed under a location other users can read (a shared drive, a
//! world-readable folder) does not pick them up. `OI`/`CI` on the directory form
//! make files and sub-directories created later — `hyperd`'s own logs, the
//! files [`super::write_owner_only_atomic`] publishes — inherit exactly the
//! same two principals.
//!
//! `SYSTEM` (`SY`) is included on purpose. It is the account that backup,
//! indexing and anti-virus services run as, and locking it out only makes those
//! fail noisily. It is not a confidentiality loss: `SYSTEM` can take ownership
//! of any file anyway, and an Unix `root` reads a `0600` file as well.
//! Administrators and `Users`/`Everyone` are not granted anything by us.
//!
//! # The trust rule ([`verify_dir_trusted`])
//!
//! The Unix check is "owned by you, nobody else can write". On Windows it is
//! "only you can get in": the directory must have a DACL, and every *effective*
//! allow ACE (inherit-only ACEs are skipped; deny ACEs only restrict) must name
//! the current user, `SYSTEM`, `BUILTIN\Administrators` or `CREATOR OWNER`; the
//! owner must be one of the same. Administrators are tolerated for the same
//! reason Unix tolerates `root`: an administrator can take any file anyway, and
//! a default `%USERPROFILE%` subdirectory inherits an ACL that lists them, so
//! requiring otherwise would reject the default location. Any other principal
//! (`Users`, `Everyone`, `Authenticated Users`, another account) or an
//! unfamiliar kind of allow ACE makes the directory untrusted.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GENERIC_WRITE, GetLastError, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, READ_CONTROL,
};

use super::super::control::platform::{UserOnlyDescriptor, current_user_sid, sid_to_string};

/// `ACE_HEADER.AceFlags` bit: the entry only applies to children (`INHERIT_ONLY_ACE`).
const ACE_FLAG_INHERIT_ONLY: u8 = 0x08;
/// `SYSTEM`.
const SID_SYSTEM: &str = "S-1-5-18";
/// `BUILTIN\Administrators`.
const SID_ADMINISTRATORS: &str = "S-1-5-32-544";
/// `CREATOR OWNER`, the placeholder that resolves to the object's owner.
const SID_CREATOR_OWNER: &str = "S-1-3-0";

/// `ACCESS_ALLOWED_ACE_TYPE` and the other ACE kinds that can grant access.
const ACE_ALLOWED: u8 = 0;
const ACE_DENIED: u8 = 1;
const ACE_ALLOWED_COMPOUND: u8 = 4;
const ACE_ALLOWED_OBJECT: u8 = 5;
const ACE_ALLOWED_CALLBACK: u8 = 9;
const ACE_ALLOWED_CALLBACK_OBJECT: u8 = 11;

/// The SDDL for a state directory owned by `sid`.
fn dir_sddl(sid: &str) -> String {
    format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)")
}

/// The SDDL for a state file owned by `sid`.
fn file_sddl(sid: &str) -> String {
    format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)")
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL character",
        ));
    }
    Ok(wide.into_iter().chain(std::iter::once(0)).collect())
}

fn win32_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(i32::try_from(code).unwrap_or(i32::MAX))
}

/// Create `dir` and any missing parents, each with the protected directory
/// DACL from the first instant it exists.
pub(super) fn create_dir_all(dir: &Path) -> io::Result<()> {
    let descriptor = UserOnlyDescriptor::from_sddl(&dir_sddl(&current_user_sid()?))?;
    let attributes = descriptor.attributes();

    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(path) = cursor {
        if path.as_os_str().is_empty() || path.exists() {
            break;
        }
        missing.push(path);
        cursor = path.parent();
    }
    if missing.is_empty() && !dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a directory", dir.display()),
        ));
    }
    for path in missing.into_iter().rev() {
        let wide = wide_path(path)?;
        // SAFETY: `wide` is NUL-terminated and `attributes` (and the
        // descriptor it points at) outlive the call.
        let ok = unsafe { CreateDirectoryW(wide.as_ptr(), &raw const attributes) };
        if ok == 0 {
            // SAFETY: reads the thread's last-error value only.
            let code = unsafe { GetLastError() };
            // Another process may have created it between the check and now.
            if !(code == ERROR_ALREADY_EXISTS && path.is_dir()) {
                return Err(win32_error(code));
            }
        }
    }
    Ok(())
}

/// Create `path` exclusively, with the protected file DACL set at creation so
/// there is no moment at which it is readable by anyone else.
pub(super) fn create_new_file(path: &Path) -> io::Result<File> {
    let descriptor = UserOnlyDescriptor::from_sddl(&file_sddl(&current_user_sid()?))?;
    let attributes = descriptor.attributes();
    let wide = wide_path(path)?;
    // SAFETY: `wide` is NUL-terminated; `attributes` and its descriptor outlive
    // the call; the template handle is null as documented.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE | READ_CONTROL,
            0,
            &raw const attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` is a valid, owned file handle returned just above.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Apply the protected directory DACL to an existing directory.
pub(super) fn restrict_dir(dir: &Path) -> io::Result<()> {
    apply_protected(dir, &dir_sddl(&current_user_sid()?))
}

/// Apply the protected file DACL to an existing file.
pub(super) fn restrict_file(file: &Path) -> io::Result<()> {
    apply_protected(file, &file_sddl(&current_user_sid()?))
}

/// Replace `path`'s DACL with the one in `sddl`, blocking inheritance.
fn apply_protected(path: &Path, sddl: &str) -> io::Result<()> {
    let descriptor = UserOnlyDescriptor::from_sddl(sddl)?;
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl: *mut ACL = ptr::null_mut();
    // SAFETY: the descriptor is valid for the call; the out-pointers are valid.
    let ok = unsafe {
        GetSecurityDescriptorDacl(
            descriptor.as_ptr(),
            &raw mut present,
            &raw mut dacl,
            &raw mut defaulted,
        )
    };
    if ok == 0 || present == 0 || dacl.is_null() {
        return Err(io::Error::other("the state DACL descriptor has no DACL"));
    }
    let wide = wide_path(path)?;
    // SAFETY: `wide` is NUL-terminated; `dacl` points into `descriptor`, alive
    // for the call; the unused owner/group/SACL arguments are null.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(win32_error(status))
    }
}

/// One allow-relevant ACE.
#[derive(Debug)]
struct Ace {
    kind: u8,
    flags: u8,
    sid: String,
}

/// What `verify` and the tests need to know about an object's security.
#[derive(Debug)]
struct Security {
    owner: String,
    has_dacl: bool,
    protected: bool,
    aces: Vec<Ace>,
}

/// Frees a `LocalAlloc`'d security descriptor on drop.
struct LocalDescriptor(*mut c_void);

impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by `Get*SecurityInfo` with `LocalAlloc`, freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// Read owner, protection flag and ACEs out of the descriptor returned by a
/// `Get*SecurityInfo` call.
///
/// # Safety
/// `owner`, `dacl` and `descriptor` must be the out-values of a successful
/// `Get*SecurityInfo` call that requested owner and DACL, and the descriptor
/// must be alive.
unsafe fn read_security(
    owner: *mut c_void,
    dacl: *mut ACL,
    descriptor: *mut c_void,
) -> io::Result<Security> {
    let owner = sid_to_string(owner)?;
    let mut control = 0_u16;
    let mut revision = 0_u32;
    // SAFETY: the descriptor is valid per this function's contract.
    if unsafe { GetSecurityDescriptorControl(descriptor, &raw mut control, &raw mut revision) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let protected = control & SE_DACL_PROTECTED != 0;
    if dacl.is_null() {
        return Ok(Security {
            owner,
            has_dacl: false,
            protected,
            aces: Vec::new(),
        });
    }
    // SAFETY: all-zero is a valid `ACL_SIZE_INFORMATION`.
    let mut info: ACL_SIZE_INFORMATION = unsafe { mem::zeroed() };
    // SAFETY: `dacl` is a valid ACL per the contract; `info` is the size the
    // call is told.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            u32::try_from(mem::size_of::<ACL_SIZE_INFORMATION>())
                .expect("ACL_SIZE_INFORMATION is a few bytes"),
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut aces = Vec::new();
    for index in 0..info.AceCount {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `index` is below the ACE count of a valid ACL.
        if unsafe { GetAce(dacl, index, &raw mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: every ACE starts with an `ACE_HEADER`.
        let header = unsafe { &*raw.cast::<windows_sys::Win32::Security::ACE_HEADER>() };
        let sid = if header.AceType == ACE_ALLOWED || header.AceType == ACE_DENIED {
            // SAFETY: a plain allowed/denied ACE is an
            // `ACCESS_ALLOWED_ACE`/`ACCESS_DENIED_ACE` whose SID starts at
            // `SidStart`.
            let sid_start = unsafe {
                (&raw mut (*raw.cast::<windows_sys::Win32::Security::ACCESS_ALLOWED_ACE>())
                    .SidStart)
                    .cast::<c_void>()
            };
            sid_to_string(sid_start)?
        } else {
            String::new()
        };
        aces.push(Ace {
            kind: header.AceType,
            flags: header.AceFlags,
            sid,
        });
    }
    Ok(Security {
        owner,
        has_dacl: true,
        protected,
        aces,
    })
}

fn security_of_path(path: &Path) -> io::Result<Security> {
    let wide = wide_path(path)?;
    let mut owner: *mut c_void = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: *mut c_void = ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; the out-pointers are valid; the group
    // and SACL out-pointers are optional.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            ptr::null_mut(),
            &raw mut dacl,
            ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(win32_error(status));
    }
    let guard = LocalDescriptor(descriptor);
    // SAFETY: the call above succeeded with exactly these arguments, and
    // `guard` keeps the descriptor alive.
    let security = unsafe { read_security(owner, dacl, guard.0) };
    drop(guard);
    security
}

fn security_of_file(file: &File) -> io::Result<Security> {
    let mut owner: *mut c_void = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: *mut c_void = ptr::null_mut();
    // SAFETY: the handle is valid while `file` is borrowed (it was opened with
    // READ_CONTROL); the out-pointers are valid.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            ptr::null_mut(),
            &raw mut dacl,
            ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(win32_error(status));
    }
    let guard = LocalDescriptor(descriptor);
    // SAFETY: as in `security_of_path`.
    let security = unsafe { read_security(owner, dacl, guard.0) };
    drop(guard);
    security
}

/// Apply the trust rule from the module docs to `security`.
fn judge(security: &Security, user_sid: &str) -> Result<(), String> {
    let permitted = |sid: &str| {
        sid == user_sid
            || sid == SID_SYSTEM
            || sid == SID_ADMINISTRATORS
            || sid == SID_CREATOR_OWNER
    };
    if !permitted(&security.owner) {
        return Err(format!(
            "it is owned by another account ({})",
            security.owner
        ));
    }
    if !security.has_dacl {
        return Err("it has no access list, so everyone can use it".to_string());
    }
    for ace in &security.aces {
        if ace.flags & ACE_FLAG_INHERIT_ONLY != 0 {
            continue; // applies to future children, not to this object
        }
        match ace.kind {
            ACE_ALLOWED if !permitted(&ace.sid) => {
                return Err(format!("its access list grants access to {}", ace.sid));
            }
            ACE_ALLOWED_COMPOUND
            | ACE_ALLOWED_OBJECT
            | ACE_ALLOWED_CALLBACK
            | ACE_ALLOWED_CALLBACK_OBJECT => {
                return Err(
                    "its access list has an access-granting entry of a kind this \
                            check does not understand"
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn untrusted(what: &str, path: &str, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{what} {path} is not private to you: {reason}"),
    )
}

/// `verify_state_dir_trusted` on Windows; see the module docs for the rule.
pub(super) fn verify_dir_trusted(dir: &Path) -> io::Result<()> {
    let metadata = std::fs::metadata(dir)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("the state directory {} is not a directory", dir.display()),
        ));
    }
    let security = security_of_path(dir)?;
    judge(&security, &current_user_sid()?)
        .map_err(|reason| untrusted("the state directory", &dir.display().to_string(), &reason))
}

/// The Windows `chmod_descriptor`: the file was created with its protected
/// DACL, so this confirms what is on disk is trusted (and not, say, replaced by
/// an inherited, wider one) before any secret is written.
pub(super) fn verify_file_trusted(file: &File) -> io::Result<()> {
    let security = security_of_file(file)?;
    if !security.protected {
        return Err(untrusted(
            "the state file",
            "being written",
            "it still inherits access entries from its directory",
        ));
    }
    judge(&security, &current_user_sid()?)
        .map_err(|reason| untrusted("the state file", "being written", &reason))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// `ACE_HEADER.AceFlags` bit: the entry was inherited (`INHERITED_ACE`).
    const ACE_FLAG_INHERITED: u8 = 0x10;

    fn user() -> String {
        current_user_sid().expect("the test process has a user SID")
    }

    fn principals(security: &Security) -> Vec<String> {
        let mut sids: Vec<String> = security
            .aces
            .iter()
            .filter(|ace| ace.kind == ACE_ALLOWED)
            .map(|ace| ace.sid.clone())
            .collect();
        sids.sort();
        sids.dedup();
        sids
    }

    fn expected_principals() -> Vec<String> {
        let mut expected = vec![user(), SID_SYSTEM.to_string()];
        expected.sort();
        expected.dedup();
        expected
    }

    #[test]
    fn a_created_directory_has_a_protected_owner_only_dacl() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state").join("nested");

        create_dir_all(&dir).unwrap();

        for path in [dir.clone(), dir.parent().unwrap().to_path_buf()] {
            let security = security_of_path(&path).unwrap();
            assert!(security.protected, "{path:?} must block inheritance");
            assert!(
                security
                    .aces
                    .iter()
                    .all(|ace| ace.flags & ACE_FLAG_INHERITED == 0),
                "{path:?} must carry no inherited ACE: {security:?}"
            );
            assert_eq!(principals(&security), expected_principals(), "{path:?}");
        }
        verify_dir_trusted(&dir).expect("the daemon-created directory is trusted");
    }

    #[test]
    fn files_created_later_inherit_the_directory_dacl() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        create_dir_all(&dir).unwrap();

        let child = dir.join("hyperd.log");
        std::fs::write(&child, b"log").unwrap();

        let security = security_of_path(&child).unwrap();
        assert_eq!(principals(&security), expected_principals(), "{security:?}");
        assert!(
            security
                .aces
                .iter()
                .all(|ace| ace.flags & ACE_FLAG_INHERITED != 0),
            "the file's ACEs must come from the directory: {security:?}"
        );
    }

    #[test]
    fn an_atomically_written_file_has_a_protected_owner_only_dacl() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.json");
        let tmp_path = dir.join("daemon.json.tmp");

        super::super::write_owner_only_atomic(&path, &tmp_path, b"{}").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let security = security_of_path(&path).unwrap();
        assert!(security.protected, "{security:?}");
        assert!(
            security
                .aces
                .iter()
                .all(|ace| ace.flags & ACE_FLAG_INHERITED == 0),
            "{security:?}"
        );
        assert_eq!(principals(&security), expected_principals(), "{security:?}");
    }

    #[test]
    fn a_loose_existing_directory_and_file_are_tightened() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("daemon.json");
        std::fs::write(&file, b"stale").unwrap();

        super::super::ensure_owner_only_dir(&dir).unwrap();

        for path in [&dir, &file] {
            let security = security_of_path(path).unwrap();
            assert!(security.protected, "{path:?}: {security:?}");
            assert_eq!(principals(&security), expected_principals(), "{path:?}");
        }
    }

    #[test]
    fn the_trusted_check_refuses_other_principals_and_accepts_administrators() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        create_dir_all(&dir).unwrap();
        let me = user();

        for (extra, name) in [
            ("BU", "Users"),
            ("WD", "Everyone"),
            ("AU", "Authenticated Users"),
        ] {
            apply_protected(
                &dir,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)(A;OICI;FA;;;{extra})"),
            )
            .unwrap();
            let error = verify_dir_trusted(&dir).expect_err(&format!(
                "an ACE for {name} must make the directory untrusted"
            ));
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{name}");
        }

        apply_protected(
            &dir,
            &format!("D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
        )
        .unwrap();
        verify_dir_trusted(&dir)
            .expect("an Administrators ACE, as in a default profile ACL, is tolerated");

        apply_protected(&dir, &dir_sddl(&me)).unwrap();
        verify_dir_trusted(&dir).expect("the daemon's own DACL is trusted");
    }

    #[test]
    fn the_trusted_check_ignores_inherit_only_and_deny_entries() {
        let security = Security {
            owner: user(),
            has_dacl: true,
            protected: true,
            aces: vec![
                Ace {
                    kind: ACE_ALLOWED,
                    flags: ACE_FLAG_INHERIT_ONLY,
                    sid: "S-1-1-0".into(),
                },
                Ace {
                    kind: ACE_DENIED,
                    flags: 0,
                    sid: "S-1-1-0".into(),
                },
                Ace {
                    kind: ACE_ALLOWED,
                    flags: 0,
                    sid: user(),
                },
            ],
        };
        judge(&security, &user()).expect("only effective allow entries count");
        let open = Security {
            has_dacl: false,
            ..security
        };
        assert!(
            judge(&open, &user()).is_err(),
            "a NULL DACL is open to everyone"
        );
    }
}
