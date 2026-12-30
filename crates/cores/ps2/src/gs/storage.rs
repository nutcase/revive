//! GS byte storage. A worker can promote a host allocation to a Metal
//! shared buffer without changing the guest length or save-state format.
use std::ops::{Deref, DerefMut};

#[derive(Default)]
pub(crate) struct Storage {
    host: Vec<u8>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    shared: Option<shared::Mapping>,
}

impl Storage {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(m) = &self.shared {
            return m.len;
        }
        self.host.len()
    }

    pub(super) fn resize(&mut self, len: usize, value: u8) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(m) = &mut self.shared {
            if len <= m.capacity {
                m.resize(len, value);
                return;
            }
            self.host = self.to_vec();
            self.shared = None;
        }
        self.host.resize(len, value);
    }

    #[cfg(test)]
    pub(super) fn extend_from_slice(&mut self, bytes: &[u8]) {
        let start = self.len();
        self.resize(start + bytes.len(), 0);
        self[start..].copy_from_slice(bytes);
    }
}

impl Deref for Storage {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &Self::Target {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(m) = &self.shared {
            return m.bytes();
        }
        &self.host
    }
}
impl DerefMut for Storage {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(m) = &mut self.shared {
            return m.bytes_mut();
        }
        &mut self.host
    }
}
impl Clone for Storage {
    fn clone(&self) -> Self {
        self.to_vec().into()
    }
}
impl From<Vec<u8>> for Storage {
    fn from(host: Vec<u8>) -> Self {
        Self {
            host,
            ..Self::default()
        }
    }
}
impl FromIterator<u8> for Storage {
    fn from_iter<T: IntoIterator<Item = u8>>(iter: T) -> Self {
        Vec::from_iter(iter).into()
    }
}
impl serde::Serialize for Storage {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        crate::state::bytes::serialize(self, s)
    }
}
impl<'de> serde::Deserialize<'de> for Storage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        crate::state::bytes::deserialize(d).map(Into::into)
    }
}
#[cfg(test)]
impl<T: AsRef<[u8]>> PartialEq<T> for Storage {
    fn eq(&self, rhs: &T) -> bool {
        &**self == rhs.as_ref()
    }
}
#[cfg(test)]
impl AsRef<[u8]> for Storage {
    fn as_ref(&self) -> &[u8] {
        self
    }
}
#[cfg(test)]
impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.deref().fmt(f)
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod shared {
    use super::Storage;
    use std::ffi::c_void;
    use std::ptr::NonNull;

    unsafe extern "C" {
        fn revive_gs_alloc(
            renderer: *mut c_void,
            size: usize,
            src: *const u8,
            len: usize,
            contents: *mut *mut u8,
        ) -> *mut c_void;
        fn revive_gs_free(buffer: *mut c_void);
    }

    pub(super) struct Mapping {
        handle: NonNull<c_void>,
        ptr: NonNull<u8>,
        pub(super) capacity: usize,
        pub(super) len: usize,
        busy: bool,
    }
    // SAFETY: the mapping owns a retained MTLBuffer, with exclusive CPU
    // access outside submission. A worker fences before returning the GS.
    unsafe impl Send for Mapping {}
    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: one retained reference. A pending command independently
            // retains its resources even if a worker exits on an error.
            unsafe { revive_gs_free(self.handle.as_ptr()) }
        }
    }
    impl Mapping {
        pub(super) fn bytes(&self) -> &[u8] {
            assert!(!self.busy);
            // SAFETY: the retained mapping covers the initialized prefix.
            unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
        pub(super) fn bytes_mut(&mut self) -> &mut [u8] {
            assert!(!self.busy);
            // SAFETY: the GPU is idle and the mapping is exclusively borrowed.
            unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
        }
        pub(super) fn resize(&mut self, len: usize, value: u8) {
            assert!(!self.busy);
            let old = self.len;
            self.len = len;
            if old < len {
                self.bytes_mut()[old..].fill(value);
            }
        }
    }

    impl Storage {
        // SAFETY: renderer must be a live ReviveGS on the current device.
        pub(in crate::gs) unsafe fn promote(
            &mut self,
            renderer: *mut c_void,
            capacity: usize,
        ) -> Option<NonNull<c_void>> {
            if let Some(m) = &self.shared {
                assert!(!m.busy);
                return Some(m.handle);
            }
            if self.host.len() > capacity {
                return None;
            }
            let mut ptr = std::ptr::null_mut();
            // SAFETY: source has len initialized bytes, copied before return.
            let handle = NonNull::new(unsafe {
                revive_gs_alloc(
                    renderer,
                    capacity,
                    self.host.as_ptr(),
                    self.host.len(),
                    &mut ptr,
                )
            })?;
            self.shared = Some(Mapping {
                handle,
                ptr: NonNull::new(ptr).unwrap(),
                capacity,
                len: self.host.len(),
                busy: false,
            });
            self.host = Vec::new();
            Some(handle)
        }
        pub(in crate::gs) fn set_busy(&mut self, busy: bool) {
            let m = self.shared.as_mut().unwrap();
            assert_ne!(m.busy, busy);
            m.busy = busy;
        }
    }
}
