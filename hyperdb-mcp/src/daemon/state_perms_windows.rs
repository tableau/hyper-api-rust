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
//! of any file anyway, and a Unix `root` reads a `0600` file as well.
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
//! requiring otherwise would reject the default location. For the same reason
//! an *elevated* daemon, whose new objects are owned by
//! `BUILTIN\Administrators` rather than by the user, is tolerated. Any other
//! principal (`Users`, `Everyone`, `Authenticated Users`, another account) or
//! an ACE kind this check does not recognise makes the directory untrusted.
//! ACE kinds are matched against an allow-list: plain allow entries are
//! checked by SID, deny entries only restrict, and the SACL-only kinds (audit,
//! alarm, mandatory label and similar) cannot grant access and are ignored
//! explicitly; every other kind, including the compound, object and callback
//! allow flavours, is refused.
//!
//! A state *file* is held to the same rule and must in addition carry no
//! inherited ACE and a non-null DACL. The `SE_DACL_PROTECTED` bit is not
//! required: the effective access is what matters, and nothing guarantees the
//! bit survives creation from a `SECURITY_ATTRIBUTES` descriptor.
//!
//! # Applying a DACL to an existing object
//!
//! [`restrict_dir`] and [`restrict_file`] first read the object's DACL and do
//! nothing when it is already the one we would set (protected, exactly the
//! current user and `SYSTEM`, the expected inheritance flags), so the steady
//! state is one read. When a change is needed they use `SetFileSecurityW`,
//! which replaces the DACL of that one object and, unlike
//! `SetNamedSecurityInfoW`, does **not** push inheritable ACEs down onto every
//! descendant. Existing children keep whatever ACEs they have, apart from the
//! regular files directly inside the directory, which the caller sweeps itself.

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
    GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetSecurityDescriptorControl, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED, SetFileSecurityW,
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

/// `ACE_HEADER.AceFlags` for the inheritable form we write on directories
/// (`OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`).
const ACE_FLAGS_DIR: u8 = 0x03;
/// `ACE_HEADER.AceFlags` bit: the entry was inherited (`INHERITED_ACE`).
const ACE_FLAG_INHERITED: u8 = 0x10;

/// `ACCESS_ALLOWED_ACE_TYPE`: the one allow kind this check understands.
const ACE_ALLOWED: u8 = 0;
/// `ACCESS_DENIED_ACE_TYPE`.
const ACE_DENIED: u8 = 1;

/// Whether `kind` only ever *restricts* access: the deny family (plain,
/// object, callback, callback-object).
const fn is_deny_kind(kind: u8) -> bool {
    matches!(kind, 1 | 6 | 10 | 12)
}

/// Whether `kind` is SACL-only (audit, alarm, mandatory label, resource
/// attribute, scoped policy, process trust label, access filter): it cannot
/// appear in a DACL and grants nothing, so it is ignored explicitly rather than
/// by default.
const fn is_sacl_only_kind(kind: u8) -> bool {
    matches!(kind, 2 | 3 | 7 | 8 | 13..=21)
}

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

/// Apply the protected directory DACL to an existing directory, unless it
/// already has exactly that.
pub(super) fn restrict_dir(dir: &Path) -> io::Result<()> {
    let user = current_user_sid()?;
    if is_already_private(&security_of_path(dir)?, &user, ACE_FLAGS_DIR) {
        return Ok(());
    }
    apply_protected(dir, &dir_sddl(&user))
}

/// Apply the protected file DACL to an existing file, unless it already has
/// exactly that.
pub(super) fn restrict_file(file: &Path) -> io::Result<()> {
    let user = current_user_sid()?;
    if is_already_private(&security_of_path(file)?, &user, 0) {
        return Ok(());
    }
    apply_protected(file, &file_sddl(&user))
}

/// Whether `security` is already what [`apply_protected`] would produce: a
/// protected DACL whose entries are exactly `user` and `SYSTEM` (allow, not
/// inherited), each carrying exactly `ace_flags`.
///
/// Deliberately stricter than [`judge`], which tolerates Administrators: such
/// an ACL is *trusted* but is still tightened to ours. The access mask is not
/// compared; a differing mask on one of our two principals is no
/// confidentiality problem.
fn is_already_private(security: &Security, user: &str, ace_flags: u8) -> bool {
    if !security.has_dacl || !security.protected {
        return false;
    }
    let mut seen_user = false;
    let mut seen_system = false;
    for ace in &security.aces {
        if ace.kind != ACE_ALLOWED || ace.flags != ace_flags {
            return false;
        }
        if ace.sid == user {
            seen_user = true;
        } else if ace.sid == SID_SYSTEM {
            seen_system = true;
        } else {
            return false;
        }
    }
    seen_user && seen_system
}

/// Replace `path`'s DACL with the one in `sddl`, blocking inheritance.
///
/// Uses `SetFileSecurityW`, which changes this one object only. It does not
/// re-apply inheritable ACEs to descendants the way `SetNamedSecurityInfoW`
/// does, so the cost does not scale with the size of the tree under `path`.
fn apply_protected(path: &Path, sddl: &str) -> io::Result<()> {
    set_dacl(path, sddl, PROTECTED_DACL_SECURITY_INFORMATION)
}

/// Set `path`'s DACL from `sddl`; `inheritance` is the
/// `(UN)PROTECTED_DACL_SECURITY_INFORMATION` flag choosing whether the result
/// blocks inheritance.
fn set_dacl(path: &Path, sddl: &str, inheritance: u32) -> io::Result<()> {
    let descriptor = UserOnlyDescriptor::from_sddl(sddl)?;
    let wide = wide_path(path)?;
    // SAFETY: `wide` is NUL-terminated; `descriptor` owns a valid security
    // descriptor carrying a DACL and outlives the call.
    let ok = unsafe {
        SetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION | inheritance,
            descriptor.as_ptr(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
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
    if owner.is_null() {
        return Err(io::Error::other("the object reports no owner"));
    }
    // SAFETY: `owner` is non-null and, per this function's contract, points at
    // the owner SID inside the live descriptor.
    let owner = unsafe { sid_to_string(owner) }?;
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
        // `GetAce` documents a non-null pointer on success; refuse a null one
        // rather than dereference it below.
        if raw.is_null() {
            return Err(io::Error::other("GetAce returned a null ACE pointer"));
        }
        // SAFETY: `raw` is non-null (checked above) and every ACE starts with
        // an `ACE_HEADER`.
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
            // SAFETY: `sid_start` points at the SID embedded in this ACE of the
            // live descriptor, which is valid for the call.
            unsafe { sid_to_string(sid_start) }?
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
        // Allow-list: anything not named here is refused.
        match ace.kind {
            ACE_ALLOWED if permitted(&ace.sid) => {}
            ACE_ALLOWED => {
                return Err(format!("its access list grants access to {}", ace.sid));
            }
            kind if is_deny_kind(kind) || is_sacl_only_kind(kind) => {}
            kind => {
                return Err(format!(
                    "its access list has an entry of a kind this check does not \
                     understand (type {kind})"
                ));
            }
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
/// DACL, so this confirms what is on disk is trusted before any secret is
/// written.
///
/// Trusted means [`judge`] passes (only permitted principals are allowed in),
/// the DACL is non-null, and no entry is inherited. The `SE_DACL_PROTECTED` bit
/// is *not* required: NTFS is not guaranteed to retain it from a creator
/// descriptor, and requiring it would stop the daemon from starting; the absence
/// of inherited entries is what actually shows the parent's ACL did not leak in.
///
/// The error does not name the file (only a handle is available here); the
/// caller adds the path.
pub(super) fn verify_file_trusted(file: &File) -> io::Result<()> {
    let security = security_of_file(file)?;
    judge_file(&security, &current_user_sid()?).map_err(|reason| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the state file being written is not private to you: {reason}"),
        )
    })
}

/// [`judge`] plus the file-only rule that nothing is inherited.
fn judge_file(security: &Security, user_sid: &str) -> Result<(), String> {
    judge(security, user_sid)?;
    if security
        .aces
        .iter()
        .any(|ace| ace.flags & ACE_FLAG_INHERITED != 0)
    {
        return Err("it still inherits access entries from its directory".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use windows_sys::Win32::Security::UNPROTECTED_DACL_SECURITY_INFORMATION;

    use super::*;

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
    fn a_created_directory_has_an_owner_only_dacl_with_nothing_inherited() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state").join("nested");

        create_dir_all(&dir).unwrap();

        for path in [dir.clone(), dir.parent().unwrap().to_path_buf()] {
            let security = security_of_path(&path).unwrap();
            // The protected bit is not asserted on its own: whether it is
            // retained from a creator descriptor is the filesystem's call. What
            // matters, and what it implies, is that nothing was inherited.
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
    fn an_atomically_written_file_has_an_owner_only_dacl_with_nothing_inherited() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.json");
        let tmp_path = dir.join("daemon.json.tmp");

        super::super::write_owner_only_atomic(&path, &tmp_path, b"{}").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        let security = security_of_path(&path).unwrap();
        assert!(
            security
                .aces
                .iter()
                .all(|ace| ace.flags & ACE_FLAG_INHERITED == 0),
            "{security:?}"
        );
        assert_eq!(principals(&security), expected_principals(), "{security:?}");
        judge_file(&security, &user()).expect("the published file passes the file trust rule");
    }

    #[test]
    fn verify_file_trusted_accepts_our_file_and_rejects_an_extra_ace() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        create_dir_all(&dir).unwrap();
        let path = dir.join("secret.json");
        drop(create_new_file(&path).unwrap());

        verify_file_trusted(&File::open(&path).unwrap())
            .expect("a file created with our DACL is trusted");

        let me = user();
        for extra in ["BU", "WD"] {
            apply_protected(
                &path,
                &format!("D:P(A;;FA;;;{me})(A;;FA;;;SY)(A;;FA;;;{extra})"),
            )
            .unwrap();
            let error = verify_file_trusted(&File::open(&path).unwrap())
                .expect_err("an extra principal must make the file untrusted");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{extra}");
        }
    }

    #[test]
    fn a_non_protected_profile_shaped_dacl_is_trusted() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        create_dir_all(&dir).unwrap();
        let me = user();

        set_dacl(
            &dir,
            &format!("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})"),
            UNPROTECTED_DACL_SECURITY_INFORMATION,
        )
        .unwrap();

        verify_dir_trusted(&dir)
            .expect("SYSTEM, Administrators and you, not protected, is the default profile shape");
    }

    #[test]
    fn a_second_ensure_on_a_correct_directory_changes_nothing() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("state");
        super::super::ensure_owner_only_dir(&dir).unwrap();
        assert!(
            is_already_private(&security_of_path(&dir).unwrap(), &user(), ACE_FLAGS_DIR),
            "a directory we created must be recognised as already correct"
        );

        // A grandchild is outside the one-level file sweep, so only a recursive
        // DACL write on `dir` could alter it.
        let nested = dir.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let grandchild = nested.join("hyperd.log");
        std::fs::write(&grandchild, b"log").unwrap();
        set_dacl(
            &grandchild,
            &format!("D:(A;;FA;;;{})(A;;FA;;;SY)(A;;FR;;;BU)", user()),
            UNPROTECTED_DACL_SECURITY_INFORMATION,
        )
        .unwrap();
        let before = format!("{:?}", security_of_path(&grandchild).unwrap());

        super::super::ensure_owner_only_dir(&dir).unwrap();

        let after = format!("{:?}", security_of_path(&grandchild).unwrap());
        assert_eq!(before, after, "a re-run must not rewrite descendants");
    }

    #[test]
    fn is_already_private_is_strict_about_principals_flags_and_protection() {
        let me = user();
        let ace = |kind, flags, sid: &str| Ace {
            kind,
            flags,
            sid: sid.to_string(),
        };
        let build = |protected, aces| Security {
            owner: user(),
            has_dacl: true,
            protected,
            aces,
        };
        let good = || {
            vec![
                ace(ACE_ALLOWED, ACE_FLAGS_DIR, &me),
                ace(ACE_ALLOWED, ACE_FLAGS_DIR, SID_SYSTEM),
            ]
        };
        assert!(is_already_private(&build(true, good()), &me, ACE_FLAGS_DIR));
        assert!(!is_already_private(
            &build(false, good()),
            &me,
            ACE_FLAGS_DIR
        ));
        assert!(!is_already_private(&build(true, good()), &me, 0));
        let mut with_admins = good();
        with_admins.push(ace(ACE_ALLOWED, ACE_FLAGS_DIR, SID_ADMINISTRATORS));
        assert!(!is_already_private(
            &build(true, with_admins),
            &me,
            ACE_FLAGS_DIR
        ));
        assert!(!is_already_private(
            &build(true, vec![ace(ACE_ALLOWED, ACE_FLAGS_DIR, &me)]),
            &me,
            ACE_FLAGS_DIR
        ));
    }

    #[test]
    fn judge_rejects_a_foreign_owner_and_unknown_ace_kinds() {
        let me = user();
        let base = |owner: &str, kind: u8| Security {
            owner: owner.to_string(),
            has_dacl: true,
            protected: true,
            aces: vec![Ace {
                kind,
                flags: 0,
                sid: me.clone(),
            }],
        };
        judge(&base(&me, ACE_ALLOWED), &me).expect("baseline passes");
        judge(&base(SID_ADMINISTRATORS, ACE_ALLOWED), &me)
            .expect("an elevated daemon's Administrators-owned objects are tolerated");
        assert!(
            judge(&base("S-1-5-21-1-2-3-500", ACE_ALLOWED), &me).is_err(),
            "another account as owner is untrusted"
        );
        for kind in [4_u8, 5, 9, 11, 22, 255] {
            assert!(
                judge(&base(&me, kind), &me).is_err(),
                "ACE type {kind} must be refused"
            );
        }
        for kind in [1_u8, 2, 3, 6, 10, 12, 17] {
            judge(&base(&me, kind), &me).unwrap_or_else(|reason| {
                panic!("restricting or SACL-only ACE type {kind} must be accepted: {reason}")
            });
        }
    }

    #[test]
    fn judge_file_rejects_an_inherited_entry() {
        let me = user();
        let security = Security {
            owner: me.clone(),
            has_dacl: true,
            protected: false,
            aces: vec![Ace {
                kind: ACE_ALLOWED,
                flags: ACE_FLAG_INHERITED,
                sid: me.clone(),
            }],
        };
        assert!(judge_file(&security, &me).is_err());
        judge(&security, &me).expect("the directory rule alone tolerates inherited entries");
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
            assert!(
                security
                    .aces
                    .iter()
                    .all(|ace| ace.flags & ACE_FLAG_INHERITED == 0),
                "{path:?}: {security:?}"
            );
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
