//! Single-use local byte pipe. Closing the server File cancels the request.
use std::fs::File;
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::{
    Foundation::{
        ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, GENERIC_ALL, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE,
    },
    Security::{
        ACL_REVISION, AddAccessAllowedAce,
        Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, SE_DACL_PROTECTED,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_FIRST_PIPE_INSTANCE,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, PIPE_ACCESS_DUPLEX,
    },
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_NOWAIT,
            PIPE_REJECT_REMOTE_CLIENTS, PeekNamedPipe,
        },
        SystemServices::SECURITY_DESCRIPTOR_REVISION,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub(super) fn request_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    // SAFETY: the OS writes exactly bytes.len() bytes into our buffer on success.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(format!("无法生成连接桥请求 ID (NTSTATUS {status:#x})"));
    }
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub(super) fn name(pid: u32) -> String {
    format!(r"\\.\pipe\dvm-bridge-v1-{pid}")
}

fn private_file(open: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<File>) -> io::Result<File> {
    let mut token = null_mut();
    // SAFETY: token is initialized by OpenProcessToken on success and owned exactly once.
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(token)
    };

    // TOKEN_USER + one SID, or ACL + one allow ACE + SID. Each is smaller than
    // 128 bytes even with SECURITY_MAX_SID_SIZE (68). Align for pointers/DWORDs.
    let mut user = [0u64; 16];
    let mut acl = [0u32; 32];
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let mut used = 0;
    let dacl = acl.as_mut_ptr().cast();
    let sd = (&raw mut descriptor).cast();
    // SAFETY: Win32 checks the buffer lengths. The user SID and ACL stay alive
    // until the file or pipe creation call consumes the absolute security descriptor.
    unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut used,
        ) == 0
            || InitializeAcl(dacl, size_of_val(&acl) as u32, ACL_REVISION) == 0
            || AddAccessAllowedAce(
                dacl,
                ACL_REVISION,
                GENERIC_ALL,
                (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            ) == 0
            || InitializeSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION) == 0
            || SetSecurityDescriptorDacl(sd, 1, dacl, 0) == 0
            || SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        open(&attrs)
    }
}

/// # Safety
/// Pass a fresh file or pipe handle, or INVALID_HANDLE_VALUE on failure.
unsafe fn owned(handle: HANDLE) -> io::Result<File> {
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(super) fn create(pid: u32) -> io::Result<File> {
    let name: Vec<u16> = name(pid).encode_utf16().chain([0]).collect();
    // SAFETY: name is NUL-terminated and attrs lives through this call.
    private_file(|attrs| unsafe {
        owned(CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            32768,
            32768,
            0,
            attrs,
        ))
    })
}

/// A plugin authenticates the server by comparing its WAIT with this nonce.
/// CREATE_NEW avoids following or deleting a pre-existing entry. The OS cleans
/// up even if the CLI exits without running destructors.
pub(super) fn ticket(home: &Path, pid: u32, id: &str) -> io::Result<File> {
    let path = home.join(format!(".dvm-bridge-{pid}.ticket"));
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the path comes from a canonical OS path and a fixed filename.
    let mut file = private_file(|attrs| unsafe {
        owned(CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE | DELETE,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            attrs,
            CREATE_NEW,
            FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        ))
    })?;
    file.write_all(id.as_bytes())?;
    Ok(file)
}

/// In PIPE_NOWAIT mode only ERROR_PIPE_CONNECTED denotes a connected client.
pub(super) fn accept(file: &File) -> io::Result<Option<u32>> {
    let mut pid = 0;
    // SAFETY: file is a live synchronous pipe, so no OVERLAPPED is required.
    unsafe {
        if ConnectNamedPipe(file.as_raw_handle(), null_mut()) != 0 {
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|e| e as u32) {
            Some(ERROR_PIPE_LISTENING) => return Ok(None),
            Some(ERROR_PIPE_CONNECTED) => {}
            _ => return Err(err),
        }
        if GetNamedPipeClientProcessId(file.as_raw_handle(), &mut pid) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(Some(pid))
}

pub(super) fn available(file: &File) -> io::Result<usize> {
    let mut bytes = 0;
    // SAFETY: query byte count only, with no output data buffer.
    unsafe {
        if PeekNamedPipe(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut bytes,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(bytes as usize)
}
