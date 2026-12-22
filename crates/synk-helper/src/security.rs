//! Users as SIDs in text form, and security descriptors written in SDDL.

use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{LocalFree, ERROR_NO_SUCH_USER, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT, SE_SERVICE,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, SidTypeUser, TokenUser, DACL_SECURITY_INFORMATION,
    LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Services::SC_HANDLE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::{from_wide_ptr, len_u32, wide, win32_error};

/// The SID of the system account, which owns the helper's pipe.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// The parts of a descriptor this crate sets and looks at.
const DESCRIBED: u32 =
    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;

/// The current user's SID as text (`S-1-5-21-...`).
pub fn user_sid() -> io::Result<String> {
    // SAFETY: the pseudo-handle of this process is always valid and needs no closing.
    process_user(unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) })
}

/// The SID, as text, of the user the process `process` runs as.
pub fn process_user(process: BorrowedHandle<'_>) -> io::Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: `process` is a live process handle; the out-pointer is valid.
    if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above opened `token` for this function alone.
    token_user(unsafe { OwnedHandle::from_raw_handle(token) }.as_handle())
}

/// The SID, as text, of the user of `token`, which needs query access.
pub(crate) fn token_user(token: BorrowedHandle<'_>) -> io::Result<String> {
    let mut buffer = vec![0u64; 64];
    let mut needed = 0;
    // SAFETY: the buffer is 512 bytes, 8-byte aligned, and its size is passed.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len_u32(buffer.len() * 8),
            &raw mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points into it, and the SID
    // stays valid while `buffer` lives.
    unsafe { sid_text((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
}

/// One of the numbers Windows keeps about `token`, which needs query access.
pub(crate) fn token_number(
    token: BorrowedHandle<'_>,
    class: TOKEN_INFORMATION_CLASS,
) -> io::Result<u32> {
    let mut number = 0u32;
    let mut needed = 0;
    // SAFETY: the pointer and size describe `number`.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            (&raw mut number).cast(),
            4,
            &raw mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(number)
}

/// The SID of the user `sid` names, in the one spelling Windows itself uses; an error when it
/// names a group, a computer or nobody.
pub(crate) fn existing_user(sid: &str) -> io::Result<String> {
    let mut parsed: PSID = null_mut();
    // SAFETY: a NUL-terminated string and a valid out-pointer; `parsed` is freed below.
    if unsafe { ConvertStringSidToSidW(wide(sid).as_ptr(), &raw mut parsed) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
    let (mut name_len, mut domain_len) = (len_u32(name.len()), len_u32(domain.len()));
    let mut kind = 0;
    // SAFETY: `parsed` is a valid SID; the buffers have the lengths passed.
    let found = unsafe {
        LookupAccountSidW(
            null(),
            parsed,
            name.as_mut_ptr(),
            &raw mut name_len,
            domain.as_mut_ptr(),
            &raw mut domain_len,
            &raw mut kind,
        )
    };
    let result = if found == 0 {
        Err(io::Error::last_os_error())
    } else if kind == SidTypeUser {
        // SAFETY: `parsed` is still allocated.
        unsafe { sid_text(parsed) }
    } else {
        Err(win32_error(ERROR_NO_SUCH_USER))
    };
    // SAFETY: allocated by `ConvertStringSidToSidW`.
    unsafe { LocalFree(parsed) };
    result
}

/// The SID, as text, of the owner of a kernel object such as a pipe. `object` needs read-control
/// access.
pub fn owner(object: BorrowedHandle<'_>) -> io::Result<String> {
    let mut owner: PSID = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: `object` is an open handle; the descriptor that `owner` points into is freed below.
    let status = unsafe {
        GetSecurityInfo(
            object.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(win32_error(status));
    }
    // SAFETY: `owner` points into `descriptor`, which is still allocated.
    let sid = unsafe { sid_text(owner) };
    // SAFETY: allocated by `GetSecurityInfo`.
    unsafe { LocalFree(descriptor) };
    sid
}

/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: the caller promises a valid SID; `text` is freed with LocalFree.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `text` is a NUL-terminated wide string from the call above.
    let sid = unsafe { from_wide_ptr(text) };
    // SAFETY: allocated by `ConvertSidToStringSidW`.
    unsafe { LocalFree(text.cast()) };
    Ok(sid)
}

/// One SDDL entry for each of `users` that allows `rights` and no more.
pub(crate) fn entries(rights: &str, users: &[String]) -> String {
    users
        .iter()
        .flat_map(|sid| ["(A;;", rights, ";;;", sid, ")"])
        .collect()
}

/// A security descriptor for a new object, freed on drop.
#[derive(Debug)]
pub struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is immutable once built, and Windows only reads it.
unsafe impl Send for Descriptor {}

impl Descriptor {
    /// Parse `sddl`, for example `O:SYD:P(A;;GA;;;SY)`.
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl = wide(sddl);
        let mut descriptor = null_mut();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed in `drop`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    /// The owner, access list and integrity label of an open object. `object` needs read-control
    /// access.
    pub fn of(object: BorrowedHandle<'_>) -> io::Result<Self> {
        let mut descriptor = null_mut();
        // SAFETY: `object` is an open handle; the descriptor is freed in `drop`.
        let status = unsafe {
            GetSecurityInfo(
                object.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DESCRIBED,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &raw mut descriptor,
            )
        };
        if status != 0 {
            return Err(win32_error(status));
        }
        Ok(Self(descriptor))
    }

    /// Only the access list of a service.
    ///
    /// # Safety
    /// `service` must be an open service handle with read-control access.
    pub(crate) unsafe fn access_list_of_service(service: SC_HANDLE) -> io::Result<Self> {
        let mut descriptor = null_mut();
        // SAFETY: the caller promises the handle; the descriptor is freed in `drop`.
        let status = unsafe {
            GetSecurityInfo(
                service,
                SE_SERVICE,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &raw mut descriptor,
            )
        };
        if status != 0 {
            return Err(win32_error(status));
        }
        Ok(Self(descriptor))
    }

    /// The descriptor as Windows itself writes it, so that two can be compared by meaning rather
    /// than by spelling: a well-known account comes back as its alias.
    pub fn to_sddl(&self) -> io::Result<String> {
        let mut text = null_mut();
        // SAFETY: a valid descriptor and out-pointer; `text` is freed below.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                self.0,
                SDDL_REVISION_1,
                DESCRIBED,
                &raw mut text,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a NUL-terminated string from the call above.
        let sddl = unsafe { from_wide_ptr(text) };
        // SAFETY: allocated by the call above.
        unsafe { LocalFree(text.cast()) };
        Ok(sddl)
    }

    /// Valid while this lives; for a `SECURITY_ATTRIBUTES`.
    pub const fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_user_is_accepted_and_its_sid_comes_back_in_windows_own_spelling() {
        let me = user_sid().unwrap();
        assert_eq!(existing_user(&me).unwrap(), me);
        for (why, sid) in [
            ("a well-known group", "S-1-5-11"),
            ("everyone", "S-1-1-0"),
            ("a local group", "S-1-5-32-544"),
            ("a group by its alias", "BA"),
            ("nobody", "S-1-5-21-1-2-3-4"),
            ("not a SID", "someone"),
            ("two entries", "S-1-5-18)(A;;GA;;;WD"),
            ("nothing", ""),
        ] {
            assert!(existing_user(sid).is_err(), "{why}");
        }
    }
}
