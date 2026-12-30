//! Conservative permission policy for a path-based update. Unknown ACE types and
//! untrusted principals with mutation rights are rejected, not guessed away.

use std::{
    ffi::c_void,
    fs::File,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr,
};

use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, GENERIC_WRITE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetAclInformation, GetSecurityDescriptorControl,
        GetTokenInformation, INHERIT_ONLY_ACE, IsValidSid, IsWellKnownSid,
        OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_ELEVATION,
        TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    },
    Storage::FileSystem::{
        CreateDirectoryW, DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES,
        FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

use super::{
    WinUpdateError,
    image::{Directory, wide},
};

#[derive(Debug)]
pub(super) struct User {
    // Pointer fields returned by GetTokenInformation point into this allocation.
    info: Vec<usize>,
    installer: Local,
}

#[derive(Debug)]
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: only initialized from Win32 APIs returning LocalAlloc memory, or null.
        unsafe { LocalFree(self.0) };
    }
}

impl User {
    #[allow(
        dead_code,
        reason = "production entry point; the integration fixture target uses fixture_current"
    )]
    pub(super) fn unelevated() -> Result<Self, WinUpdateError> {
        Self::from_current_token(true)
    }

    #[cfg(test)]
    pub(super) fn fixture_current() -> Result<Self, WinUpdateError> {
        Self::from_current_token(false)
    }

    /// Update-path user check. Production requires the ordinary non-elevated token; test
    /// builds reuse the same token inspection without rejecting an elevated CI runner.
    #[allow(
        dead_code,
        reason = "used by product entry points not compiled into the fixture integration target"
    )]
    pub(super) fn for_update() -> Result<Self, WinUpdateError> {
        #[cfg(test)]
        {
            Self::fixture_current()
        }
        #[cfg(not(test))]
        {
            Self::unelevated()
        }
    }

    fn from_current_token(require_unelevated: bool) -> Result<Self, WinUpdateError> {
        let mut raw = ptr::null_mut();
        // SAFETY: current process pseudo handle, with a valid output pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(WinUpdateError::win32("OpenProcessToken"));
        }
        // SAFETY: a successful OpenProcessToken returns a new owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut bytes = 0;
        // SAFETY: live token and correctly sized output for TokenElevation.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut bytes,
            )
        } == 0
        {
            return Err(WinUpdateError::win32("TokenElevation"));
        }
        if require_unelevated && elevation.TokenIsElevated != 0 {
            return Err(WinUpdateError::Unavailable("elevated process token"));
        }
        // SAFETY: size probe with null data pointer, followed by an aligned buffer.
        let probe = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::null_mut(),
                0,
                &mut bytes,
            )
        };
        if probe != 0
            || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || !(size_of::<TOKEN_USER>()..=4096).contains(&(bytes as usize))
        {
            return Err(WinUpdateError::win32("TokenUser size"));
        }
        let mut info = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        // SAFETY: the data pointer is aligned for TOKEN_USER and the allocation covers `bytes`.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                info.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        } == 0
        {
            return Err(WinUpdateError::win32("TokenUser"));
        }
        // Windows Modules Installer owns the system volume root on some installations.
        // Its fixed service SID is a trusted OS owner, not an arbitrary service SID.
        let installer_sid = wide(std::ffi::OsStr::new(
            "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
        ));
        let mut installer = ptr::null_mut();
        // SAFETY: NUL-terminated SID and writable pointer; result is LocalAlloc memory.
        if unsafe { ConvertStringSidToSidW(installer_sid.as_ptr(), &mut installer) } == 0
            || installer.is_null()
        {
            return Err(WinUpdateError::win32("TrustedInstaller SID"));
        }
        let user = Self {
            info,
            installer: Local(installer),
        };
        // SAFETY: the SID pointer comes from a successful TokenUser query.
        if unsafe { IsValidSid(user.sid()) } == 0 {
            return Err(WinUpdateError::Unavailable("invalid token SID"));
        }
        Ok(user)
    }

    fn sid(&self) -> PSID {
        // SAFETY: aligned allocation initialized by TokenUser and retained for the SID lifetime.
        unsafe { (*self.info.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn trusted(&self, sid: PSID) -> bool {
        // SAFETY: both SIDs are live and structurally valid Win32 output.
        unsafe {
            EqualSid(sid, self.sid()) != 0
                || EqualSid(sid, self.installer.0) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        }
    }

    pub(super) fn check_directory(
        &self,
        directory: &Directory,
        private: bool,
    ) -> Result<(), WinUpdateError> {
        directory.check_chain(|file, path, leaf| self.check(file, path, leaf, leaf && private))
    }

    #[cfg(test)]
    pub(super) fn check_private_leaf(&self, directory: &Directory) -> Result<(), WinUpdateError> {
        directory.check_chain(|file, path, leaf| {
            if leaf {
                self.check(file, path, true, true)
            } else {
                Ok(())
            }
        })
    }

    pub(super) fn check_file(&self, file: &File, path: &Path) -> Result<(), WinUpdateError> {
        self.check(file, path, true, false)
    }

    fn check(
        &self,
        file: &File,
        path: &Path,
        leaf: bool,
        private: bool,
    ) -> Result<(), WinUpdateError> {
        let reject = || WinUpdateError::unsafe_path(path);
        let (mut owner, mut dacl, mut sd) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        // SAFETY: live file has READ_CONTROL; successful outputs reference the returned descriptor.
        let code = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd,
            )
        };
        let sd = Local(sd);
        if code != 0 {
            return Err(WinUpdateError::io(
                path,
                io::Error::from_raw_os_error(code as i32),
            ));
        }
        if sd.0.is_null() || owner.is_null() || dacl.is_null() {
            return Err(reject());
        }
        // SAFETY: owner is a SID from this live security descriptor.
        if unsafe { IsValidSid(owner) } == 0 || !self.trusted(owner) {
            return Err(reject());
        }
        if private {
            let (mut control, mut revision) = (0, 0);
            // SAFETY: live descriptor and exact-width output pointers.
            if unsafe { GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) } == 0
                || control & SE_DACL_PROTECTED == 0
            {
                return Err(reject());
            }
        }
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: live DACL and correctly sized output.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(reject());
        }
        let acl_len = info.AclBytesInUse as usize;
        if acl_len < size_of::<ACL>() || acl_len > 0x10_000 {
            return Err(reject());
        }
        // SAFETY: `dacl` is a live, aligned ACL from the security descriptor and
        // `AclBytesInUse` is its validated byte length from GetAclInformation.
        let acl = unsafe { std::slice::from_raw_parts(dacl.cast::<u8>(), acl_len) };
        let mut offset = size_of::<ACL>();
        for _ in 0..info.AceCount {
            let header_end = offset.checked_add(4).ok_or_else(reject)?;
            if header_end > acl.len() {
                return Err(reject());
            }
            let ace_type = acl[offset];
            let ace_flags = acl[offset + 1];
            let ace_size = usize::from(u16::from_le_bytes([acl[offset + 2], acl[offset + 3]]));
            let next = offset
                .checked_add(ace_size)
                .filter(|&end| ace_size >= 4 && end <= acl.len())
                .ok_or_else(reject)?;
            offset = next;
            if u32::from(ace_flags) & INHERIT_ONLY_ACE != 0 {
                continue;
            }
            match ace_type {
                1 => continue, // Access denied ACEs never grant mutation rights.
                0 if ace_size >= size_of::<ACCESS_ALLOWED_ACE>() + 4 => (),
                _ => return Err(reject()),
            }
            let mask_bytes: [u8; 4] = acl[next - ace_size + 4..next - ace_size + 8]
                .try_into()
                .map_err(|_| reject())?;
            let mask = u32::from_le_bytes(mask_bytes);
            // Basic ACCESS_ALLOWED_ACE: SID starts after the ACE header and access mask.
            let sid = acl[next - ace_size + 8..]
                .as_ptr()
                .cast_mut()
                .cast::<c_void>();
            // SAFETY: the ACE size and ACL bounds above cover the SID header; Windows
            // IsValidSid validates the full SID structure within the copied ACE bytes.
            if unsafe { IsValidSid(sid) } == 0 {
                return Err(reject());
            }
            // On an ancestor, sibling creation is harmless, but altering the directory's
            // attributes/ACL or deleting members could redirect the pinned path. On the leaf
            // no untrusted writer may create, delete or alter any object.
            const MUTATE_ANCESTOR: u32 = GENERIC_ALL
                | GENERIC_WRITE
                | DELETE
                | WRITE_DAC
                | WRITE_OWNER
                | FILE_WRITE_ATTRIBUTES
                | FILE_WRITE_EA
                | FILE_DELETE_CHILD;
            const ADD_OR_WRITE: u32 = FILE_WRITE_DATA | FILE_APPEND_DATA;
            let forbidden = if private {
                u32::MAX
            } else {
                MUTATE_ANCESTOR | if leaf { ADD_OR_WRITE } else { 0 }
            };
            let trusted = if private {
                // SAFETY: both valid SIDs are live. Private ACLs allow only this user and OS administrators/SYSTEM.
                unsafe {
                    EqualSid(sid, self.sid()) != 0
                        || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                        || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                }
            } else {
                self.trusted(sid)
            };
            if mask & forbidden != 0 && !trusted {
                return Err(reject());
            }
        }
        Ok(())
    }

    pub(super) fn create_private_directory(&self, path: &Path) -> Result<(), WinUpdateError> {
        let mut sid = ptr::null_mut();
        // SAFETY: current user SID is valid and output pointer writable.
        if unsafe { ConvertSidToStringSidW(self.sid(), &mut sid) } == 0 || sid.is_null() {
            return Err(WinUpdateError::win32("ConvertSidToStringSidW"));
        }
        let sid_alloc = Local(sid.cast());
        // SAFETY: API returned a NUL-terminated string retained by sid_alloc.
        let sid = unsafe { windows::core::PCWSTR(sid).to_string() }
            .map_err(|_| WinUpdateError::Unavailable("invalid token SID text"))?;
        drop(sid_alloc);
        let sddl = wide(std::ffi::OsStr::new(&format!(
            "O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        )));
        let mut sd = ptr::null_mut();
        // SAFETY: NUL-terminated descriptor text and initialized writable output.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut sd,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(WinUpdateError::win32("create private security descriptor"));
        }
        let sd = Local(sd);
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        // SAFETY: both the descriptor and NUL-terminated validated path live through the call.
        if unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attrs) } == 0 {
            return Err(WinUpdateError::io(path, io::Error::last_os_error()));
        }
        Ok(())
    }
}
