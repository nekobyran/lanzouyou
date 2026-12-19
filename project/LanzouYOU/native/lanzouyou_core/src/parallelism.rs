#[cfg(any(target_os = "linux", target_os = "android"))]
use std::fs;

#[cfg(test)]
const MIB: u64 = 1024 * 1024;

const NETWORK_STACK_ESTIMATE_BYTES: u64 = 256 * 1024;
const BLOCKING_STACK_ESTIMATE_BYTES: u64 = 512 * 1024;
const SEARCH_WORKER_ESTIMATE_BYTES: u64 = 2 * 1024 * 1024;
// Plus 2.2.5 allows search to grow with the device budget up to this ceiling.
// The global executor stays demand-driven and the source scheduler still ramps
// from a small warm-up window, shrinking when failures outweigh progress.
pub(crate) const MAX_SEARCH_WORKERS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeviceCapacity {
    logical_cpus: usize,
    available_memory_bytes: Option<u64>,
}

impl DeviceCapacity {
    fn detect() -> Self {
        Self {
            logical_cpus: std::thread::available_parallelism()
                .expect("logical CPU count must be available")
                .get(),
            available_memory_bytes: available_memory_bytes(),
        }
    }

    fn cpu_base(self) -> usize {
        let logical = self.logical_cpus.max(1) as f64;
        (logical * (1.0 + logical.sqrt())).ceil().max(1.0) as usize
    }

    fn cpu_network_capacity(self) -> usize {
        let logical = self.logical_cpus.max(1) as f64;
        ((self.cpu_base() as f64) * logical.sqrt()).ceil().max(1.0) as usize
    }

    fn adaptive_working_set(self, stack_bytes: u64) -> u64 {
        let Some(bytes) = self.available_memory_bytes else {
            return stack_bytes.max(1);
        };
        let scale = (self.logical_cpus.max(1) as u64)
            .saturating_mul(self.cpu_base().max(1) as u64)
            .max(1);
        stack_bytes.saturating_add(bytes / scale).max(1)
    }

    fn memory_capacity(self, working_set_bytes: u64) -> usize {
        let Some(bytes) = self.available_memory_bytes else {
            return usize::MAX;
        };
        usize::try_from(bytes / working_set_bytes.max(1))
            .unwrap_or(usize::MAX)
            .max(1)
    }

    fn network_capacity(self) -> usize {
        self.cpu_network_capacity()
            .min(self.memory_capacity(self.adaptive_working_set(NETWORK_STACK_ESTIMATE_BYTES)))
            .max(1)
    }

    fn search_workers(self, demand: usize) -> usize {
        if demand == 0 {
            return 0;
        }
        let capacity = self.available_memory_bytes.map_or_else(
            || self.network_capacity(),
            |available| {
                usize::try_from(available / 2 / SEARCH_WORKER_ESTIMATE_BYTES)
                    .unwrap_or(usize::MAX)
                    .max(1)
            },
        );
        demand.min(capacity).min(MAX_SEARCH_WORKERS)
    }

    fn blocking_capacity(self) -> usize {
        let logical = self.logical_cpus.max(1);
        self.cpu_network_capacity().max(logical).min(
            self.memory_capacity(self.adaptive_working_set(BLOCKING_STACK_ESTIMATE_BYTES))
                .max(logical),
        )
    }
}

pub(crate) fn device_parallelism() -> usize {
    DeviceCapacity::detect().logical_cpus
}

pub(crate) fn network_worker_capacity() -> usize {
    DeviceCapacity::detect().network_capacity()
}

pub(crate) fn network_workers(demand: usize) -> usize {
    if demand == 0 {
        return 0;
    }
    demand.min(network_worker_capacity()).max(1)
}

pub(crate) fn search_workers(demand: usize) -> usize {
    DeviceCapacity::detect().search_workers(demand)
}

pub(crate) fn transfer_worker_capacity() -> usize {
    network_worker_capacity()
}

pub(crate) fn runtime_async_workers() -> usize {
    DeviceCapacity::detect().logical_cpus
}

pub(crate) fn runtime_blocking_workers() -> usize {
    DeviceCapacity::detect().blocking_capacity()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn available_memory_bytes() -> Option<u64> {
    let raw = fs::read_to_string("/proc/meminfo").expect("/proc/meminfo must be readable");
    let line = raw
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))
        .expect("/proc/meminfo must expose MemAvailable");
    let kib = line
        .split_whitespace()
        .nth(1)
        .expect("MemAvailable must contain a value")
        .parse::<u64>()
        .expect("MemAvailable must be an integer");
    Some(
        kib.checked_mul(1024)
            .expect("available memory byte count must fit u64"),
    )
}

#[cfg(target_os = "windows")]
fn available_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = unsafe { std::mem::zeroed::<MEMORYSTATUSEX>() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let result = unsafe { GlobalMemoryStatusEx(&mut status) };
    assert_ne!(result, 0, "GlobalMemoryStatusEx must succeed");
    Some(status.ullAvailPhys)
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "android")))]
fn available_memory_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_io_budget_allows_wide_io_on_two_cpu_with_memory() {
        let device = DeviceCapacity {
            logical_cpus: 2,
            available_memory_bytes: Some(1024 * MIB),
        };
        let workers = device.search_workers(2_016);
        assert_eq!(workers, MAX_SEARCH_WORKERS);
        assert_eq!(workers, 256);
        assert_eq!(device.network_capacity(), 8);
        let smaller = DeviceCapacity {
            logical_cpus: 2,
            available_memory_bytes: Some(382 * MIB),
        };
        assert_eq!(smaller.search_workers(2_016), 95);
    }

    #[test]
    fn test_search_io_budget_is_bounded_by_low_memory() {
        let device = DeviceCapacity {
            logical_cpus: 2,
            available_memory_bytes: Some(8 * MIB),
        };
        assert_eq!(device.search_workers(2_016), 2);
        let modest = DeviceCapacity {
            logical_cpus: 2,
            available_memory_bytes: Some(64 * MIB),
        };
        assert_eq!(modest.search_workers(2_016), 16);
        assert!(16 < MAX_SEARCH_WORKERS);
    }

    #[test]
    fn test_search_io_budget_obeys_demand_and_zero_demand() {
        let device = DeviceCapacity {
            logical_cpus: 2,
            available_memory_bytes: Some(1024 * MIB),
        };
        assert_eq!(device.search_workers(0), 0);
        assert_eq!(device.search_workers(3), 3);
        assert_eq!(device.search_workers(2_016), MAX_SEARCH_WORKERS);
    }

    #[test]
    fn device_parallelism_is_non_zero() {
        assert!(device_parallelism() > 0);
        assert!(network_worker_capacity() > 0);
        assert!(runtime_async_workers() > 0);
        assert!(runtime_blocking_workers() >= runtime_async_workers());
    }

    #[test]
    fn network_capacity_scales_with_device_and_memory() {
        let narrow = DeviceCapacity {
            logical_cpus: 2,
            available_memory_bytes: Some(64 * MIB),
        };
        let wide = DeviceCapacity {
            logical_cpus: 16,
            available_memory_bytes: Some(8 * 1024 * MIB),
        };
        assert!(wide.network_capacity() > narrow.network_capacity());

        let memory_limited = DeviceCapacity {
            logical_cpus: 32,
            available_memory_bytes: Some(NETWORK_STACK_ESTIMATE_BYTES),
        };
        assert_eq!(memory_limited.network_capacity(), 1);
    }

    #[test]
    fn demand_never_expands_device_concurrency() {
        let capacity = network_worker_capacity();
        assert_eq!(network_workers(0), 0);
        assert!(network_workers(capacity.saturating_add(1)) <= capacity);
    }
}
