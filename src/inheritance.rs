//! Read-only ACL comparison. The Windows sandbox normally grants the project
//! inheritable write access. A moved subtree can lack that grant even when its
//! DACL is not protected. Do not add directory hints for healthy subtrees.
use std::{collections::HashSet, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::Win32::Security::{
    ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetFileSecurityW,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, SE_DACL_PROTECTED,
};

type Grants = HashSet<Vec<u8>>;

// An unavailable, protected or nonstandard ACL is not evidence of a broken
// inheritance chain. Keep the original project-only policy in those cases.
fn grants(path: &Path, project: bool) -> Option<Grants> {
    let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut needed = 0;
    // SAFETY: name is terminated. The size query has no output buffer.
    unsafe {
        GetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if needed == 0 || needed > 128 * 1024 {
        return None;
    }
    let mut storage = vec![0u32; (needed as usize).div_ceil(4)];
    let sd = storage.as_mut_ptr().cast();
    let (mut control, mut revision) = (0, 0);
    let (mut present, mut acl, mut defaulted) = (0, ptr::null_mut::<ACL>(), 0);
    let mut result = Grants::new();
    // SAFETY: Windows produces the self-relative descriptor in aligned storage
    // of at least needed bytes. Its ACL and ACE pointers are used only after
    // successful calls, while the same storage remains alive and unchanged.
    unsafe {
        if GetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION,
            sd,
            needed,
            &mut needed,
        ) == 0
            || GetSecurityDescriptorControl(sd, &mut control, &mut revision) == 0
            || (!project && control & SE_DACL_PROTECTED != 0)
            || GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted) == 0
            || present == 0
            || acl.is_null()
        {
            return None;
        }
        for index in 0..u32::from((*acl).AceCount) {
            let mut ace = ptr::null_mut();
            if GetAce(acl, index, &mut ace) == 0 || ace.is_null() {
                return None;
            }
            let header = &*ace.cast::<ACE_HEADER>();
            // Only ordinary ACCESS_ALLOWED_ACE entries. In particular, never
            // treat an explicit deny as a missing workspace grant.
            if header.AceType != 0 || header.AceSize < 16 {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ace.cast::<u8>(), header.AceSize as usize);
            // FILE_ADD_FILE, OBJECT_INHERIT | CONTAINER_INHERIT, no
            // NO_PROPAGATE or INHERIT_ONLY. Bytes after header + mask are SID.
            if bytes[4] & 2 != 0 && header.AceFlags & 15 == 3 {
                result.insert(bytes[8..].to_owned());
            }
        }
    }
    Some(result)
}

pub(super) fn retain_missing(root: &Path, dirs: &mut Vec<std::path::PathBuf>) {
    if dirs.is_empty() {
        return;
    }
    let Some(source) = grants(root, true).filter(|s| !s.is_empty()) else {
        dirs.clear();
        return;
    };
    dirs.retain(|dir| grants(dir, false).is_some_and(|target| !source.is_subset(&target)));
}
