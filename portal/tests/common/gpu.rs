//! A stand-in GPU for the stream tests: the portal allocates its dma-bufs there instead of on
//! this machine's render node.
//!
//! Its dma-bufs are memfds, which the fake Skarn writes frames into and the tests' consumer
//! reads, as a GPU's are rendered into and sampled. It allocates the way NVIDIA's GBM does:
//! LINEAR only without usage flags, its block-linear layout rather than LINEAR from a list with
//! both, and INVALID reported for a buffer asked for as LINEAR alone (older drivers), which the
//! portal must never pass on. Its rows are padded to 256 bytes and its planes start 256 bytes
//! into their fds, so that a portal that assumed `width × 4` rows at offset 0 would show it.

use std::io;
use std::sync::{Arc, Mutex};

use rustix::fs::MemfdFlags;
use xdg_desktop_portal_skarn::capture::constraints::MOD_INVALID;
use xdg_desktop_portal_skarn::capture::dmabuf::{Allocation, Allocator, MOD_LINEAR, Plane};

/// Where a plane starts in its fd.
pub const OFFSET: u32 = 256;

/// The stride of a row of `width` pixels: padded to 256 bytes.
pub fn stride(width: u32) -> u32 {
    (width * 4).next_multiple_of(256)
}

/// The stand-in GPU, shared by the test and the portal's media thread.
#[derive(Clone)]
pub struct FakeGpu {
    /// The `dmabuf_device` it is.
    device: u64,
    /// `(fourcc, modifier)` of every layout it allocates.
    layouts: Vec<(u32, u64)>,
    /// How many more allocations work before it refuses every one, as a driver out of memory
    /// does; `None`: all of them.
    budget: Arc<Mutex<Option<usize>>>,
    /// Every allocation that worked: `fourcc WxH modifier`.
    allocations: Arc<Mutex<Vec<String>>>,
    /// How often the portal opened it.
    opened: Arc<Mutex<u32>>,
}

impl FakeGpu {
    /// A GPU that is `dmabuf_device` `device` and allocates `layouts`.
    pub fn new(device: u64, layouts: &[(u32, &[u64])]) -> Self {
        FakeGpu {
            device,
            layouts: layouts
                .iter()
                .flat_map(|(fourcc, modifiers)| modifiers.iter().map(|modifier| (*fourcc, *modifier)))
                .collect(),
            budget: Arc::default(),
            allocations: Arc::default(),
            opened: Arc::default(),
        }
    }

    /// Opens it as the portal's opener does, for its device only.
    pub fn open(&self, device: u64) -> Result<Box<dyn Allocator>, String> {
        if device != self.device {
            return Err(format!("the stand-in GPU is {:#x}, not {device:#x}", self.device));
        }
        *self.opened.lock().unwrap() += 1;
        Ok(Box::new(self.clone()))
    }

    /// Lets `allocations` more allocations work, then refuses every one.
    pub fn refuse_after(&self, allocations: usize) {
        *self.budget.lock().unwrap() = Some(allocations);
    }

    /// The allocations that worked so far.
    pub fn allocations(&self) -> Vec<String> {
        self.allocations.lock().unwrap().clone()
    }

    /// How often the portal opened it.
    pub fn opened(&self) -> u32 {
        *self.opened.lock().unwrap()
    }
}

impl Allocator for FakeGpu {
    fn describe(&self) -> String {
        "the stand-in GPU".into()
    }

    fn plane_count(&self, _fourcc: u32, _modifier: u64) -> Option<u32> {
        Some(1)
    }

    fn allocate(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
        rendering: bool,
    ) -> io::Result<Allocation> {
        let einval = || io::Error::from_raw_os_error(22);
        if rendering && modifiers.contains(&MOD_LINEAR) {
            return Err(einval());
        }
        let known: Vec<u64> = modifiers
            .iter()
            .copied()
            .filter(|modifier| self.layouts.contains(&(fourcc, *modifier)))
            .collect();
        let modifier = known
            .iter()
            .copied()
            .find(|modifier| *modifier != MOD_LINEAR)
            .or(known.first().copied())
            .ok_or_else(einval)?;
        if let Some(budget) = self.budget.lock().unwrap().as_mut() {
            if *budget == 0 {
                return Err(io::Error::from_raw_os_error(12));
            }
            *budget -= 1;
        }
        let stride = stride(width);
        let fd = rustix::fs::memfd_create("fake-gpu", MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, u64::from(OFFSET + stride * height))?;
        let name = String::from_utf8_lossy(&fourcc.to_le_bytes()).into_owned();
        self.allocations
            .lock()
            .unwrap()
            .push(format!("{name} {width}x{height} {modifier:#x}"));
        Ok(Allocation {
            modifier: if modifiers == [MOD_LINEAR] {
                MOD_INVALID
            } else {
                modifier
            },
            planes: vec![Plane {
                fd,
                offset: OFFSET,
                stride,
            }],
            owner: Box::new(()),
        })
    }
}
