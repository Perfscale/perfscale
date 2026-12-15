//! Host resource readers for the shipper's adaptive delivery gates.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Default)]
pub struct RamReader {
    system: Mutex<sysinfo::System>,
}

impl RamReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(&self) -> Option<f64> {
        let mut system = self.system.lock().unwrap();
        system.refresh_memory();
        usage_percent(system.used_memory(), system.total_memory())
    }
}

#[derive(Debug)]
pub struct DiskReader {
    path: PathBuf,
    disks: Mutex<sysinfo::Disks>,
}

impl DiskReader {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            path: path.canonicalize().unwrap_or(path),
            disks: Mutex::new(sysinfo::Disks::new_with_refreshed_list()),
        }
    }

    pub fn sample(&self) -> Option<f64> {
        self.sample_at(&self.path)
    }

    fn sample_at(&self, path: &Path) -> Option<f64> {
        let mut disks = self.disks.lock().unwrap();
        disks.refresh(true);
        let disk = disks
            .iter()
            .filter(|disk| path.starts_with(disk.mount_point()))
            .max_by_key(|disk| disk.mount_point().as_os_str().len())?;
        let total = disk.total_space();
        usage_percent(total.checked_sub(disk.available_space())?, total)
    }
}

#[derive(Debug)]
pub struct NetworkReader {
    previous: Mutex<Option<(Instant, u64)>>,
    networks: Mutex<sysinfo::Networks>,
}

impl Default for NetworkReader {
    fn default() -> Self {
        Self {
            previous: Mutex::new(None),
            networks: Mutex::new(sysinfo::Networks::new_with_refreshed_list()),
        }
    }
}

impl NetworkReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Combined receive/transmit throughput in decimal megabits per second.
    pub fn sample(&self) -> Option<f64> {
        let mut networks = self.networks.lock().unwrap();
        networks.refresh(true);
        let bytes = networks
            .values()
            .map(|network| {
                total_network_bytes(network.total_received(), network.total_transmitted())
            })
            .sum();
        let now = Instant::now();
        let previous = self.previous.lock().unwrap().replace((now, bytes))?;
        throughput_mbps(
            bytes,
            previous.1,
            now.duration_since(previous.0).as_secs_f64(),
        )
    }
}

fn total_network_bytes(received: u64, transmitted: u64) -> u64 {
    received + transmitted
}

fn usage_percent(used: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| used as f64 / total as f64 * 100.0)
}

fn throughput_mbps(current: u64, previous: u64, elapsed_secs: f64) -> Option<f64> {
    if elapsed_secs <= 0.0 {
        return None;
    }
    Some(current.checked_sub(previous)? as f64 * 8.0 / elapsed_secs / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentage_rejects_an_unknown_total() {
        assert_eq!(usage_percent(25, 100), Some(25.0));
        assert_eq!(usage_percent(1, 0), None);
    }

    #[test]
    fn network_rate_is_combined_megabits_per_second() {
        assert_eq!(throughput_mbps(2_000_000, 1_000_000, 0.5), Some(16.0));
        assert_eq!(throughput_mbps(1, 2, 1.0), None);
        assert_eq!(throughput_mbps(2, 1, 0.0), None);
    }

    #[test]
    fn ram_reader_returns_a_host_percentage() {
        let percentage = RamReader::new().sample().expect("host memory is readable");
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        let expected = usage_percent(system.used_memory(), system.total_memory()).unwrap();
        assert!((percentage - expected).abs() < 1.0);
    }

    #[test]
    fn disk_reader_selects_the_deepest_mount() {
        let reader = DiskReader::new(".");
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let percentage = reader.sample().expect("working filesystem is readable");
            let direct = reader
                .sample_at(&reader.path.clone())
                .expect("direct filesystem read");
            let disks = sysinfo::Disks::new_with_refreshed_list();
            let disk = disks
                .iter()
                .filter(|disk| reader.path.starts_with(disk.mount_point()))
                .max_by_key(|disk| disk.mount_point().as_os_str().len())
                .unwrap();
            let expected = usage_percent(
                disk.total_space() - disk.available_space(),
                disk.total_space(),
            )
            .unwrap();
            assert!((percentage - expected).abs() < 0.01);
            assert!((direct - expected).abs() < 0.01);
        }
    }

    #[test]
    fn network_reader_combines_rx_and_tx_after_the_baseline() {
        assert_eq!(total_network_bytes(7, 5), 12);
        let reader = NetworkReader::new();
        assert!(reader.sample().is_none());
        let rate = reader.sample().expect("second host network sample");
        assert!(rate >= 0.0);
    }
}
