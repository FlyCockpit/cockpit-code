//! File access policy used for Windows atomic replacements.
use std::{fs::File, io, os::windows::io::AsRawHandle, ptr::null_mut, slice};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        ACL, ACL_SIZE_INFORMATION, ATTRIBUTE_SECURITY_INFORMATION, AclSizeInformation,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, EqualSid, GROUP_SECURITY_INFORMATION, GetAclInformation,
        GetSecurityDescriptorControl, GetSecurityDescriptorSacl, LABEL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SCOPE_SECURITY_INFORMATION,
        SE_DACL_PRESENT, SE_DACL_PROTECTED, SE_SACL_PROTECTED,
    },
};

mod publication;
pub use publication::{Destination, Original, StagedFile};

// SECURITY_INFORMATION bits declared in winnt.h.
const PROCESS_TRUST_LABEL_SECURITY_INFORMATION: u32 = 0x80;
const ACCESS_FILTER_SECURITY_INFORMATION: u32 = 0x100;

/// An owned snapshot of the owner, primary group, DACL and SACL access policy.
pub struct Security {
    descriptor: PSECURITY_DESCRIPTOR,
    owner: PSID,
    group: PSID,
    dacl: *mut ACL,
    policy: *mut ACL,
}

// SAFETY: the allocation is immutable after capture, its interior pointers
// are never exposed, and LocalFree can run on any thread.
unsafe impl Send for Security {}
unsafe impl Sync for Security {}

impl Security {
    /// Capture access and integrity policy with READ_CONTROL, without requesting
    /// the privileged audit portions of the SACL.
    pub fn read(file: &File) -> io::Result<Self> {
        let mut security = Self {
            descriptor: null_mut(),
            owner: null_mut(),
            group: null_mut(),
            dacl: null_mut(),
            policy: null_mut(),
        };
        // SAFETY: the live handle and writable outputs remain valid for the call.
        let error = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | GROUP_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | LABEL_SECURITY_INFORMATION
                    | ATTRIBUTE_SECURITY_INFORMATION
                    | SCOPE_SECURITY_INFORMATION
                    | PROCESS_TRUST_LABEL_SECURITY_INFORMATION
                    | ACCESS_FILTER_SECURITY_INFORMATION,
                &mut security.owner,
                &mut security.group,
                &mut security.dacl,
                null_mut(),
                &mut security.descriptor,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        if security.descriptor.is_null() || security.owner.is_null() || security.group.is_null() {
            return Err(io::Error::other("file security descriptor is incomplete"));
        }
        let (mut present, mut defaulted) = (0, 0);
        // SAFETY: the security descriptor is live, and all outputs are writable.
        if unsafe {
            GetSecurityDescriptorSacl(
                security.descriptor,
                &mut present,
                &mut security.policy,
                &mut defaulted,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(security)
    }

    /// Verify the access and integrity policy on a live file handle.
    pub fn verify_replacement(&self, file: &File) -> io::Result<()> {
        self.verify_policy(&Self::read(file)?)
    }

    fn verify_policy(&self, new: &Self) -> io::Result<()> {
        // Windows can merge inherited entries when assigning a descriptor at creation.
        if self.control()? != new.control()?
            || !same_sid(self.owner, new.owner)
            || !same_sid(self.group, new.group)
            || acl_entries(self.dacl)? != acl_entries(new.dacl)?
            || acl_entries(self.policy)? != acl_entries(new.policy)?
        {
            return Err(io::Error::other(
                "file owner, group, access list or mandatory security policy differs from the captured descriptor",
            ));
        }
        Ok(())
    }

    fn control(&self) -> io::Result<u16> {
        let (mut control, mut revision) = (0, 0);
        // SAFETY: the descriptor is live and both outputs are writable.
        if unsafe { GetSecurityDescriptorControl(self.descriptor, &mut control, &mut revision) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(control & (SE_DACL_PRESENT | SE_DACL_PROTECTED | SE_SACL_PROTECTED))
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocated the descriptor, or left it null.
        unsafe { LocalFree(self.descriptor) };
    }
}

fn same_sid(left: PSID, right: PSID) -> bool {
    left == right || (!left.is_null() && !right.is_null() && unsafe { EqualSid(left, right) != 0 })
}

fn acl_entries(acl: *const ACL) -> io::Result<Option<(u8, Vec<u8>)>> {
    if acl.is_null() {
        return Ok(None);
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: the ACL belongs to the live descriptor and the output fits.
    if unsafe {
        GetAclInformation(
            acl,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // Compare the ACEs without the ACL header or unused capacity.
    let len = info.AclBytesInUse as usize - size_of::<ACL>();
    // SAFETY: GetAclInformation reports the length of the contiguous ACEs.
    let entries = unsafe { slice::from_raw_parts(acl.add(1).cast::<u8>(), len) };
    Ok(Some((unsafe { (*acl).AclRevision }, entries.to_vec())))
}
