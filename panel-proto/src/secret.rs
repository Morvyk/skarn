//! Secrets in memory (01 §6.5, contract A27): one type holds every secret byte, [`SecretPage`],
//! and [`Secret`] is a password on its way from Skarn's field to skarn-auth.
//!
//! `mlockall` does not fit a `RLIMIT_MEMLOCK` of a few MiB (every later mapping would count, and
//! threads, the allocator and PAM's `dlopen` would start failing), so only the pages that hold
//! secrets are locked: a `SecretPage` is one page, `mlock`ed (when the limit allows: a refusal is
//! logged once and is not fatal) and `MADV_DONTDUMP`, holding at most [`MAX_SECRET`] bytes, never
//! reallocated, zeroed and unlocked when dropped.
//!
//! Dropped pages stay mapped, zeroed and unlocked, in a small pool of the dropping thread and are
//! reused by the next `SecretPage` made there, so a lock screen that makes a page per attempt
//! does not map and unmap one every time and at most a few pages are ever locked. A page beyond
//! the pool's size is unmapped.

use std::cell::RefCell;
use std::fmt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::io::Errno;
use rustix::mm::{Advice, MapFlags, ProtFlags};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroize;

/// The longest secret: 1 KiB (01 §6.5). No PAM password needs more, and polkit's line protocol
/// could not take much more; a longer one on the wire is a protocol error.
pub const MAX_SECRET: usize = 1024;

/// Dropped pages each thread keeps for reuse.
const POOL_PAGES: usize = 4;

/// A secret does not fit, or no page could be mapped for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// It would be this many bytes, more than [`MAX_SECRET`].
    TooLong(usize),
    /// `mmap` failed.
    Map(Errno),
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::TooLong(len) => write!(f, "a secret of {len} bytes (at most {MAX_SECRET})"),
            SecretError::Map(errno) => write!(f, "cannot map a page for a secret: {errno}"),
        }
    }
}

impl std::error::Error for SecretError {}

/// One page-aligned page that holds at most [`MAX_SECRET`] bytes of a secret: locked in memory
/// when the limit allows, left out of core dumps, never reallocated, and zeroed and unlocked when
/// dropped.
pub struct SecretPage {
    /// The page, `page_size()` bytes, page-aligned (`mmap` returns it so).
    ptr: NonNull<u8>,
    /// Bytes of the secret at the start of the page.
    len: usize,
    /// Whether `mlock` succeeded.
    locked: bool,
}

// The page is owned by this value alone: nothing else holds its pointer while it lives.
unsafe impl Send for SecretPage {}
unsafe impl Sync for SecretPage {}

/// Pages dropped on this thread: zeroed, unlocked, still mapped. Unmapped when the thread ends.
struct Pool(Vec<NonNull<u8>>);

impl Drop for Pool {
    fn drop(&mut self) {
        for ptr in self.0.drain(..) {
            // Mapped by `map_page` with this length, and referenced by nothing else.
            let _ = unsafe { rustix::mm::munmap(ptr.as_ptr().cast(), page_size()) };
        }
    }
}

thread_local! {
    static POOL: RefCell<Pool> = const { RefCell::new(Pool(Vec::new())) };
}

/// `mlock` refused once already: said once at `debug`, then silent.
static LOCK_REFUSED: AtomicBool = AtomicBool::new(false);

fn page_size() -> usize {
    rustix::param::page_size()
}

/// A fresh anonymous page (zero-filled by the kernel) marked `MADV_DONTDUMP`.
fn map_page() -> Result<NonNull<u8>, Errno> {
    // An anonymous private mapping of one page, at an address of the kernel's choosing.
    let ptr = unsafe {
        rustix::mm::mmap_anonymous(
            std::ptr::null_mut(),
            page_size(),
            ProtFlags::READ | ProtFlags::WRITE,
            MapFlags::PRIVATE,
        )
    }?;
    let ptr = NonNull::new(ptr.cast::<u8>()).ok_or(Errno::NOMEM)?;
    // The page was just mapped with this length. Failing to exclude it from dumps is not fatal
    // (skarn-auth also turns dumps off for the whole process).
    let _ = unsafe { rustix::mm::madvise(ptr.as_ptr().cast(), page_size(), Advice::LinuxDontDump) };
    Ok(ptr)
}

impl SecretPage {
    /// An empty page, from this thread's pool or freshly mapped, then locked when the limit
    /// allows.
    pub fn new() -> Result<SecretPage, SecretError> {
        let pooled = POOL.try_with(|pool| pool.borrow_mut().0.pop()).ok().flatten();
        let ptr = match pooled {
            Some(ptr) => ptr,
            None => map_page().map_err(SecretError::Map)?,
        };
        // The page is ours and mapped for `page_size()` bytes.
        let locked = match unsafe { rustix::mm::mlock(ptr.as_ptr().cast(), page_size()) } {
            Ok(()) => true,
            Err(errno) => {
                if !LOCK_REFUSED.swap(true, Ordering::Relaxed) {
                    tracing::debug!("cannot lock a page for secrets in memory ({errno}); it may be swapped out");
                }
                false
            }
        };
        Ok(SecretPage { ptr, len: 0, locked })
    }

    /// A page holding a copy of `bytes`.
    pub fn from_bytes(bytes: &[u8]) -> Result<SecretPage, SecretError> {
        if bytes.len() > MAX_SECRET {
            return Err(SecretError::TooLong(bytes.len()));
        }
        let mut page = SecretPage::new()?;
        page.extend_from_slice(bytes)?;
        Ok(page)
    }

    /// The secret's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        // The first `len` bytes of the page are initialised (the page is zero-filled when mapped
        // and only ever written below `MAX_SECRET`).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// The secret as text, when it is UTF-8 (a password field writes only text).
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.as_bytes()).ok()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Always [`MAX_SECRET`].
    pub fn capacity(&self) -> usize {
        MAX_SECRET
    }

    /// Whether the page is locked in memory (`mlock` may be refused by `RLIMIT_MEMLOCK`).
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// The page's address, for tests that check alignment and what remains after a drop.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// Appends `bytes`, all or nothing.
    pub fn extend_from_slice(&mut self, bytes: &[u8]) -> Result<(), SecretError> {
        let len = self.len + bytes.len();
        if len > MAX_SECRET {
            return Err(SecretError::TooLong(len));
        }
        // `len <= MAX_SECRET < page_size()`: within the page, which nothing else references.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.as_ptr().add(self.len), bytes.len()) };
        self.len = len;
        Ok(())
    }

    /// Appends a character, all or nothing.
    pub fn push_char(&mut self, c: char) -> Result<(), SecretError> {
        self.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes())
    }

    /// Removes the last character (a UTF-8 sequence, or one byte when the tail is not UTF-8), for
    /// Backspace. Returns whether anything was removed.
    pub fn pop_char(&mut self) -> bool {
        let bytes = self.as_bytes();
        let Some(last) = bytes.len().checked_sub(1) else {
            return false;
        };
        let start = (last.saturating_sub(3)..=last)
            .find(|&at| std::str::from_utf8(&bytes[at..]).is_ok_and(|tail| tail.chars().count() == 1))
            .unwrap_or(last);
        self.truncate(start);
        true
    }

    /// Shortens the secret to `len` bytes, zeroing the rest.
    pub fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.bytes_mut(len, self.len).zeroize();
            self.len = len;
        }
    }

    /// Empties the secret, zeroing it.
    pub fn clear(&mut self) {
        self.truncate(0);
    }

    fn bytes_mut(&mut self, from: usize, to: usize) -> &mut [u8] {
        // `from <= to <= MAX_SECRET < page_size()`, and `&mut self` makes the access exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr().add(from), to - from) }
    }
}

impl Drop for SecretPage {
    fn drop(&mut self) {
        // The whole secret area, whatever `len` says: zeroize's writes are volatile.
        self.bytes_mut(0, MAX_SECRET).zeroize();
        if self.locked {
            // Locked by `new` with this length.
            let _ = unsafe { rustix::mm::munlock(self.ptr.as_ptr().cast(), page_size()) };
        }
        let ptr = self.ptr;
        let kept = POOL
            .try_with(|pool| {
                let mut pool = pool.borrow_mut();
                let keep = pool.0.len() < POOL_PAGES;
                if keep {
                    pool.0.push(ptr);
                }
                keep
            })
            .unwrap_or(false);
        if !kept {
            // Mapped by `map_page` with this length; this value was its only owner.
            let _ = unsafe { rustix::mm::munmap(ptr.as_ptr().cast(), page_size()) };
        }
    }
}

impl fmt::Debug for SecretPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretPage(<redacted>)")
    }
}

/// A password or other secret on its way between Skarn and skarn-auth (01 §6.5). Its bytes live
/// in a [`SecretPage`]; `Debug` prints `Secret(<redacted>)`; it has no `Display` and no `Clone`.
/// Encoded as postcard bytes, and decoded straight into a fresh page (the link's buffers are
/// zeroed after use, `wire`); a secret longer than [`MAX_SECRET`] fails the decode, which is a
/// protocol error.
pub struct Secret(SecretPage);

impl Secret {
    /// A secret holding a copy of `bytes`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Secret, SecretError> {
        SecretPage::from_bytes(bytes).map(Secret)
    }

    /// Takes a page filled elsewhere (the kit's secret field) without copying it.
    pub fn from_page(page: SecretPage) -> Secret {
        Secret(page)
    }

    /// The secret's bytes, for the one place that hands them on (PAM, polkit's agent helper).
    pub fn expose(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The page, for tests.
    pub fn page(&self) -> &SecretPage {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Compares without stopping at the first difference, so that equality tests (the round-trip
/// tests of the auth messages) do not add a timing channel.
impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (self.expose(), other.expose());
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

impl Eq for Secret {}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.expose())
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SecretVisitor;

        impl Visitor<'_> for SecretVisitor {
            type Value = Secret;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "at most {MAX_SECRET} bytes of a secret")
            }

            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Secret, E> {
                Secret::from_bytes(bytes).map_err(|err| E::custom(err))
            }
        }

        deserializer.deserialize_bytes(SecretVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire;

    #[test]
    fn debug_is_redacted() {
        let secret = Secret::from_bytes(b"hunter2").unwrap();
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        assert_eq!(format!("{:?}", secret.page()), "SecretPage(<redacted>)");
        assert_eq!(format!("{:#?}", Some(&secret)), "Some(\n    Secret(<redacted>),\n)");
    }

    /// 01 §14.2 / A27: the buffer is zero after the drop. The page stays mapped in this thread's
    /// pool, so reading it after the drop reads the very bytes that held the secret.
    #[test]
    fn the_page_is_zero_after_drop() {
        let secret = Secret::from_bytes(&[0xa5; MAX_SECRET]).unwrap();
        let ptr = secret.page().as_ptr();
        assert!(
            unsafe { std::slice::from_raw_parts(ptr, MAX_SECRET) }
                .iter()
                .all(|&b| b == 0xa5)
        );
        drop(secret);
        // Still mapped (pooled by this thread, which makes no other page before this read).
        let after = unsafe { std::slice::from_raw_parts(ptr, page_size()) };
        assert!(after.iter().all(|&b| b == 0), "the secret's page was not zeroed");
    }

    #[test]
    fn a_page_is_aligned_bounded_and_locked_when_allowed() {
        let mut page = SecretPage::new().unwrap();
        assert_eq!(page.as_ptr() as usize % page_size(), 0, "page-aligned");
        assert_eq!(page.capacity(), MAX_SECRET);
        assert!(page.extend_from_slice(&[1; MAX_SECRET]).is_ok());
        assert_eq!(page.extend_from_slice(&[1]), Err(SecretError::TooLong(MAX_SECRET + 1)));
        assert_eq!(page.len(), MAX_SECRET, "a refused append leaves the secret as it was");
        assert_eq!(
            Secret::from_bytes(&[0; MAX_SECRET + 1]).unwrap_err(),
            SecretError::TooLong(MAX_SECRET + 1)
        );

        // `mlock` works when RLIMIT_MEMLOCK has room (a refusal is not an error: `new` succeeded
        // above either way). One page is far below any default limit, so here it must be locked
        // whenever the limit is not zero.
        let limit = rustix::process::getrlimit(rustix::process::Resource::Memlock);
        if limit.current.is_none_or(|bytes| bytes >= 64 * 1024) {
            assert!(
                page.is_locked(),
                "a page should be locked with RLIMIT_MEMLOCK {limit:?}"
            );
        }
    }

    #[test]
    fn editing_zeroes_what_it_removes() {
        let mut page = SecretPage::new().unwrap();
        for c in "pä$€𝄞".chars() {
            page.push_char(c).unwrap();
        }
        assert_eq!(page.as_str(), Some("pä$€𝄞"));
        let ptr = page.as_ptr();
        assert!(page.pop_char());
        assert_eq!(page.as_str(), Some("pä$€"));
        let len = page.len();
        assert!(
            unsafe { std::slice::from_raw_parts(ptr.add(len), 4) }
                .iter()
                .all(|&b| b == 0)
        );
        assert!(page.pop_char() && page.pop_char() && page.pop_char() && page.pop_char());
        assert!(page.is_empty() && !page.pop_char());
        page.extend_from_slice(&[0xff, 0xfe]).unwrap();
        assert!(page.pop_char());
        assert_eq!(page.as_bytes(), &[0xff]);
        page.clear();
        assert!(page.is_empty());
        assert_eq!(unsafe { *ptr }, 0);
    }

    #[test]
    fn secrets_round_trip_and_longer_ones_are_refused() {
        let secret = Secret::from_bytes("correct horse".as_bytes()).unwrap();
        let bytes = wire::encode(&secret).unwrap();
        let back: Secret = wire::decode(&bytes).unwrap();
        assert_eq!(back, secret);
        assert_ne!(back, Secret::from_bytes(b"correct horsf").unwrap());

        let max: Secret = wire::decode(&wire::encode(&Secret::from_bytes(&[7; MAX_SECRET]).unwrap()).unwrap()).unwrap();
        assert_eq!(max.len(), MAX_SECRET);

        // What a peer could send: postcard bytes of 1025 bytes.
        let long = wire::encode(&Bytes(&[7; MAX_SECRET + 1])).unwrap();
        assert!(matches!(wire::decode::<Secret>(&long), Err(wire::WireError::Decode(_))));
    }

    /// A slice serialised as postcard bytes, as `Secret` is.
    struct Bytes<'a>(&'a [u8]);

    impl Serialize for Bytes<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_bytes(self.0)
        }
    }
}
