//! Windows: keep `acs`'s directory private, as mode `0700` does on Unix.
//!
//! The directory gets a DACL of its own: full control for this user, SYSTEM
//! and the Administrators group (the principals of a user profile), marked
//! inheritable and *protected*, so nothing comes from the parent directory.
//! Windows applies it to what is already inside, and what is created later
//! inherits it. Without this, a root outside the profile (`ACS_HOME=D:\acs`)
//! inherits the drive's ACL, which usually lets every local user read the
//! nkey seeds and the refresh token, and create `daemon.stop`.
//!
//! A DACL that is already protected is left alone: it was set by an earlier
//! run, or on purpose by the directory's owner. That also keeps a run from
//! walking the whole tree (two Python venvs) every time.
use anyhow::{bail, Context, Result};
use std::{ffi::OsStr, os::windows::ffi::OsStrExt, path::Path, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetNamedSecurityInfoW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation, TokenUser,
        ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

/// Make `dir` private to this user unless its DACL is already protected.
pub fn private_dir(dir: &Path) -> Result<()> {
    if !protected(dir)? {
        restrict(dir).with_context(|| {
            format!(
                "cannot make {} private to this user; keep ACS_HOME on an NTFS drive",
                dir.display()
            )
        })?;
    }
    Ok(())
}

/// The DACL `restrict` sets, in SDDL: allow (`A`) full control (`FA`) to
/// the user, SYSTEM (`SY`) and Administrators (`BA`), inherited by files
/// (`OI`) and directories (`CI`), and nothing from the parent (`P`).
fn private_sddl(user: &str) -> String {
    format!("D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
}

fn restrict(dir: &Path) -> Result<()> {
    let sddl = wide(OsStr::new(&private_sddl(&user_sid()?)));
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: a NUL-terminated string; the descriptor is freed by `Local`.
    let made = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    };
    if made == 0 {
        return Err(std::io::Error::last_os_error()).context("invalid security descriptor");
    }
    let _sd = Local(sd);
    let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut::<ACL>());
    // SAFETY: `sd` is the valid descriptor made above; `dacl` points into it.
    let read = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
    if read == 0 || present == 0 {
        bail!("security descriptor without a DACL");
    }
    let path = wide(dir.as_os_str());
    // SAFETY: a NUL-terminated path; `dacl` stays valid while `_sd` lives.
    let error = unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if error != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(error as i32).into());
    }
    Ok(())
}

/// Whether `path`'s DACL is protected: it inherits nothing from its parent.
pub fn protected(path: &Path) -> Result<bool> {
    let (sd, _) = dacl_of(path)?;
    let (mut control, mut revision) = (0u16, 0u32);
    // SAFETY: `sd` holds a valid descriptor until it is dropped.
    if unsafe { GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) } == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot read the DACL");
    }
    Ok(control & SE_DACL_PROTECTED != 0)
}

/// This process's user, as a SID string (`S-1-5-21-…`).
pub fn user_sid() -> Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo-handle of this process; `token` is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot open the process token");
    }
    let mut needed = 0u32;
    // SAFETY: a size query without a buffer, then a read into a buffer of
    // that size; `u64` elements keep TOKEN_USER's pointer field aligned.
    let (buf, read, error) = unsafe {
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
        let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        let read = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        let error = std::io::Error::last_os_error();
        CloseHandle(token);
        (buf, read, error)
    };
    if read == 0 {
        return Err(error).context("cannot read the process's user");
    }
    // SAFETY: the buffer now holds a TOKEN_USER whose SID points into it.
    unsafe { sid_string((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
}

/// A SID as text.
///
/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_string(sid: PSID) -> Result<String> {
    let mut text = null_mut::<u16>();
    if ConvertSidToStringSidW(sid, &mut text) == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot format a SID");
    }
    let _text = Local(text.cast());
    let len = (0..).take_while(|&i| *text.add(i) != 0).count();
    Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
        text, len,
    )))
}

/// `path`'s security descriptor (freed on drop) and the DACL inside it,
/// which is null when the file system has none (FAT, exFAT).
fn dacl_of(path: &Path) -> Result<(Local, *mut ACL)> {
    let name = wide(path.as_os_str());
    let (mut sd, mut dacl): (PSECURITY_DESCRIPTOR, *mut ACL) = (null_mut(), null_mut());
    // SAFETY: a NUL-terminated path; the descriptor is freed by `Local`.
    let error = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    };
    if error != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(error as i32))
            .with_context(|| format!("cannot read the DACL of {}", path.display()));
    }
    Ok((Local(sd), dacl))
}

/// Memory the system allocated with `LocalAlloc`, freed on drop.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: allocated by the API that returned it; freed once.
            unsafe { LocalFree(self.0) };
        }
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL_SIZE_INFORMATION,
    };

    /// `ACCESS_ALLOWED_ACE_TYPE`, which windows-sys keeps in another module.
    const ACCESS_ALLOWED: u8 = 0;

    /// The SIDs `path`'s DACL allows anything to (`S-1-5-…`), in order. An
    /// entry of another type (a deny, say) is listed as `type <n>`.
    fn allowed_sids(path: &Path) -> Vec<String> {
        let (_sd, dacl) = dacl_of(path).unwrap();
        assert!(!dacl.is_null(), "{} has no DACL", path.display());
        let mut size = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` points into the descriptor `_sd` keeps alive, and
        // every index read is below its ACE count.
        unsafe {
            assert_ne!(
                GetAclInformation(
                    dacl,
                    (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                ),
                0
            );
            (0..size.AceCount)
                .map(|index| {
                    let mut ace = null_mut();
                    assert_ne!(GetAce(dacl, index, &mut ace), 0);
                    let header = &*(ace as *const ACE_HEADER);
                    if header.AceType == ACCESS_ALLOWED {
                        let allowed = ace as *const ACCESS_ALLOWED_ACE;
                        sid_string(std::ptr::addr_of!((*allowed).SidStart) as PSID).unwrap()
                    } else {
                        format!("type {}", header.AceType)
                    }
                })
                .collect()
        }
    }

    #[test]
    fn the_root_and_everything_in_it_become_private_to_this_user() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("acs");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("creds")).unwrap();
        std::fs::write(root.join("creds").join("before.creds"), "seed").unwrap();
        // A new directory inherits its parent's DACL, like ACS_HOME=D:\acs.
        assert!(!protected(&root).unwrap());

        private_dir(&root).unwrap();
        assert!(protected(&root).unwrap());
        std::fs::write(root.join("after.json"), "{}").unwrap();
        let mut want = vec![
            user_sid().unwrap(),
            "S-1-5-18".to_owned(),     // SYSTEM
            "S-1-5-32-544".to_owned(), // Administrators
        ];
        want.sort();
        want.dedup();
        // The root, what was already inside, and a file created after.
        for path in [
            root.clone(),
            root.join("creds"),
            root.join("creds").join("before.creds"),
            root.join("after.json"),
        ] {
            let mut sids = allowed_sids(&path);
            sids.sort();
            sids.dedup();
            assert_eq!(sids, want, "{}", path.display());
        }
        // Protected now, so a second run changes nothing.
        private_dir(&root).unwrap();
        assert!(protected(&root).unwrap());
    }

    #[test]
    fn the_private_dacl_names_the_user_system_and_administrators() {
        assert_eq!(
            private_sddl("S-1-5-21-1-2-3-1001"),
            "D:P(A;OICI;FA;;;S-1-5-21-1-2-3-1001)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        );
        assert!(user_sid().unwrap().starts_with("S-1-5-"));
    }
}
