use std::{
    fs::File,
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr,
};

use anyhow::{Result, ensure};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GENERIC_ALL, GENERIC_WRITE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation, INHERIT_ONLY_ACE,
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID, SECURITY_MAX_SID_SIZE, TOKEN_QUERY,
        TOKEN_USER, TokenUser, WinAnonymousSid, WinAuthenticatedUserSid,
        WinBuiltinAdministratorsSid, WinBuiltinAnyPackageSid, WinBuiltinGuestsSid,
        WinBuiltinUsersSid, WinInteractiveSid, WinNetworkSid, WinWorldSid,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
        GetFileInformationByHandle, WRITE_DAC, WRITE_OWNER,
    },
    System::{
        SystemServices::ACCESS_ALLOWED_ACE_TYPE,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub(super) fn open(path: &Path, directory: bool, lock: bool) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(lock).create(lock);
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
    if directory {
        // Pin the directory against renames during file creation and loading.
        flags |= FILE_FLAG_BACKUP_SEMANTICS;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    options.custom_flags(flags).open(path)
}

// TOKEN_USER includes a pointer to a SID appended in the same buffer.
#[repr(C)]
struct UserInfo {
    user: TOKEN_USER,
    sid: [u8; SECURITY_MAX_SID_SIZE as usize],
}

fn process_user() -> io::Result<Box<UserInfo>> {
    let mut info = Box::new(UserInfo {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    });
    let mut token = ptr::null_mut();
    let mut len = 0;
    // SAFETY: The process token is opened for this query only. The boxed
    // buffer is aligned for TOKEN_USER and does not move when returned.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let ok = GetTokenInformation(
            token,
            TokenUser,
            ptr::from_mut(&mut *info).cast(),
            size_of::<UserInfo>() as u32,
            &mut len,
        );
        let error = (ok == 0).then(io::Error::last_os_error);
        CloseHandle(token);
        if let Some(error) = error {
            return Err(error);
        }
    }
    Ok(info)
}

const MUTATE: u32 = GENERIC_ALL
    | GENERIC_WRITE
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD;

pub(super) fn check(file: &File, directory: bool) -> Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut owner: PSID = ptr::null_mut();
    let mut acl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let user = process_user()?;
    // SAFETY: The handle stays live across both calls. The owner and ACL
    // returned by GetSecurityInfo borrow the allocated descriptor until LocalFree.
    unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(
            info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "設定の保存場所にリパースポイントは使用できない"
        );
        ensure!(
            directory || info.nNumberOfLinks == 1,
            "設定ファイルが複数箇所にリンクされている"
        );
        let code = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        );
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code as i32).into());
        }
        let result = check_acl(owner, acl, user.user.User.Sid);
        LocalFree(descriptor);
        result
    }
}

// SAFETY: All SIDs and the ACL must be valid for this call, or null.
unsafe fn check_acl(owner: PSID, acl: *const ACL, user: PSID) -> Result<()> {
    unsafe {
        ensure!(
            !owner.is_null() && !acl.is_null(),
            "設定のアクセス制御がない"
        );
        ensure!(
            (!user.is_null() && EqualSid(owner, user) != 0)
                || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0,
            "設定の所有者が異なる"
        );
        // Reject broad write grants. Preserve machine-specific ACL entries
        // and never reset the user's or administrator's permissions.
        for index in 0..u32::from((*acl).AceCount) {
            let mut entry = ptr::null_mut();
            if GetAce(acl, index, &mut entry) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            let header = &*entry.cast::<ACE_HEADER>();
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            {
                continue;
            }
            let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
            if (*ace).Mask & MUTATE != 0 {
                let sid = ptr::addr_of_mut!((*ace).SidStart).cast();
                for group in [
                    WinWorldSid,
                    WinAuthenticatedUserSid,
                    WinBuiltinUsersSid,
                    WinBuiltinGuestsSid,
                    WinNetworkSid,
                    WinAnonymousSid,
                    WinInteractiveSid,
                    WinBuiltinAnyPackageSid,
                ] {
                    ensure!(
                        IsWellKnownSid(sid, group) == 0,
                        "設定の書き込み権限が広すぎる"
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn reject_broad_write_permissions_and_unexpected_owners() {
    use windows_sys::Win32::Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    };
    // Build descriptors in memory only; never change permissions on disk.
    for (sddl, expected) in [
        ("O:BAD:(A;;FA;;;BA)(A;;FA;;;SY)", true),
        ("O:BAD:(A;;FW;;;WD)", false),
        ("O:BAD:(A;;GW;;;AU)", false),
        ("O:BAD:(A;;FA;;;BU)", false),
        ("O:BUD:(A;;FA;;;BA)", false),
    ] {
        let input = sddl.encode_utf16().chain([0]).collect::<Vec<_>>();
        let mut descriptor = ptr::null_mut();
        let mut owner = ptr::null_mut();
        let mut acl = ptr::null_mut();
        let mut defaulted = 0;
        let mut present = 0;
        // SAFETY: Both returned pointers borrow the descriptor until LocalFree.
        unsafe {
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    input.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    ptr::null_mut()
                ),
                0
            );
            assert_ne!(
                GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted),
                0
            );
            assert_ne!(
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted),
                0
            );
            let result = check_acl(owner, acl, ptr::null_mut());
            LocalFree(descriptor);
            assert_eq!(result.is_ok(), expected, "{sddl}");
        }
    }
}
