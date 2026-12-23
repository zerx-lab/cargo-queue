//! How much of the machine is in use right now.
//!
//! The load average is no help here: it trails by a minute, so it still reports an idle machine
//! long after a build has filled it.

use std::{
    collections::VecDeque,
    thread,
    time::{Duration, Instant},
};

/// Long enough to look past the short single-threaded phases of a build.
const WINDOW: Duration = Duration::from_secs(2);

pub struct Load {
    pub cores: usize,
    /// Cores in use, averaged over the last `WINDOW`. `None` until it has been watched that long,
    /// or where it can't be measured.
    pub busy: Option<f64>,
    pub memory: Option<Memory>,
}

pub struct Memory {
    pub total: u64,
    /// Free, or reclaimable without compressing or swapping.
    pub available: u64,
    /// The system reports memory pressure.
    pub tight: bool,
}

/// CPU time of all cores since boot. The counters wrap around.
#[derive(Clone, Copy)]
struct Ticks {
    total: u32,
    idle: u32,
}

pub struct Meter {
    system: system::System,
    cores: usize,
    samples: VecDeque<(Instant, Ticks)>,
}

impl Meter {
    pub fn new() -> Self {
        Self { system: system::System::new(), cores: cores(), samples: VecDeque::new() }
    }

    /// Call this regularly: `busy` covers the time between calls.
    pub fn sample(&mut self) -> Load {
        let now = Instant::now();
        if let Some(ticks) = self.system.ticks() {
            self.samples.push_back((now, ticks));
        }
        while self.samples.get(1).is_some_and(|(at, _)| now - *at >= WINDOW) {
            self.samples.pop_front();
        }
        Load { cores: self.cores, busy: self.busy(now), memory: self.system.memory() }
    }

    fn busy(&self, now: Instant) -> Option<f64> {
        let ((begun, first), (_, last)) = (self.samples.front()?, self.samples.back()?);
        let total = last.total.wrapping_sub(first.total);
        if now - *begun < WINDOW || total == 0 {
            return None;
        }
        let idle = last.idle.wrapping_sub(first.idle);
        Some((1.0 - f64::from(idle) / f64::from(total)) * self.cores as f64)
    }
}

pub fn cores() -> usize {
    thread::available_parallelism().map_or(1, usize::from)
}

#[cfg(target_os = "macos")]
mod system {
    use super::{Memory, Ticks};
    use std::{ffi::CStr, mem};

    pub struct System {
        host: libc::mach_port_t,
    }

    impl System {
        pub fn new() -> Self {
            // Kept, because every call adds a reference to the port.
            // SAFETY: no preconditions.
            #[allow(deprecated)]
            let host = unsafe { libc::mach_host_self() };
            Self { host }
        }

        pub fn ticks(&self) -> Option<Ticks> {
            // SAFETY: this is the type that belongs to the flavor.
            let info: libc::host_cpu_load_info = unsafe { self.statistics(libc::HOST_CPU_LOAD_INFO) }?;
            Some(Ticks {
                total: info.cpu_ticks.iter().fold(0, |sum, ticks| sum.wrapping_add(*ticks)),
                idle: info.cpu_ticks[libc::CPU_STATE_IDLE as usize],
            })
        }

        pub fn memory(&self) -> Option<Memory> {
            // SAFETY: this is the type that belongs to the flavor.
            let info: libc::vm_statistics64 = unsafe { self.statistics(libc::HOST_VM_INFO64) }?;
            // SAFETY: no preconditions.
            let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
            // Speculative pages count as free and as file-backed.
            let pages = u64::from(info.free_count.saturating_sub(info.speculative_count))
                + u64::from(info.external_page_count)
                + u64::from(info.purgeable_count);
            Some(Memory {
                total: sysctl(c"hw.memsize")?,
                available: pages * page,
                tight: sysctl(c"kern.memorystatus_vm_pressure_level")? > 1,
            })
        }

        /// # Safety
        /// `T` must be the plain C struct that `flavor` fills in.
        unsafe fn statistics<T>(&self, flavor: libc::c_int) -> Option<T> {
            let mut count = (size_of::<T>() / size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
            // SAFETY: all-zero is valid for the struct, and `count` is its size.
            unsafe {
                let mut info: T = mem::zeroed();
                let result = libc::host_statistics64(self.host, flavor, (&raw mut info).cast(), &mut count);
                (result == libc::KERN_SUCCESS).then_some(info)
            }
        }
    }

    /// Reads an integer of up to 64 bits.
    fn sysctl(name: &CStr) -> Option<u64> {
        let mut value = 0u64;
        let mut size = size_of::<u64>();
        // SAFETY: the buffer is `size` bytes long. A shorter value fills the low bytes, as all
        // Macs are little-endian.
        let result = unsafe {
            libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &mut size, std::ptr::null_mut(), 0)
        };
        (result == 0).then_some(value)
    }
}

/// Nothing is measured elsewhere, which leaves runs going one at a time.
#[cfg(not(target_os = "macos"))]
mod system {
    use super::{Memory, Ticks};

    pub struct System;

    impl System {
        pub fn new() -> Self {
            Self
        }

        pub fn ticks(&self) -> Option<Ticks> {
            None
        }

        pub fn memory(&self) -> Option<Memory> {
            None
        }
    }
}
