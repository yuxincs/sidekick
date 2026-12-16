mod temperature;

use host_agent_core::{config::Exposure, protocol::Metrics, service::MetricsProvider};
use std::fmt;
use sysinfo::System;

/// Format readings for the terminal and desktop without rounding the raw metrics.
#[derive(Clone, Copy)]
pub enum Reading {
    Percent(f32),
    Bytes(u64),
    Celsius(f32),
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Percent(value) => write!(f, "{value:.1}%"),
            Self::Bytes(bytes) => write!(f, "{:.2} GB", *bytes as f64 / 1_000_000_000.0),
            Self::Celsius(value) => write!(f, "{value:.1} °C"),
        }
    }
}

pub struct HostMetrics {
    system: System,
    cpu_primed: bool,
}

impl HostMetrics {
    pub fn new() -> Result<Self, sysinfo::Error> {
        Ok(Self {
            system: System::new()?,
            cpu_primed: false,
        })
    }
}

impl MetricsProvider for HostMetrics {
    fn sample(&mut self, exposure: Exposure) -> Metrics {
        let mut metrics = Metrics::default();
        if exposure.cpu {
            self.system.refresh_cpu_usage();
            if self.cpu_primed {
                metrics.cpu_percent = Some(self.system.global_cpu_usage());
            }
            self.cpu_primed = true;
        } else {
            self.cpu_primed = false;
        }
        if exposure.memory {
            self.system.refresh_memory();
            if self.system.total_memory() > 0 {
                metrics.memory_bytes = Some(self.system.used_memory());
            }
        }
        temperature::sample(exposure, &mut metrics);
        metrics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_collectors_return_no_data() {
        let mut provider = HostMetrics::new().unwrap();
        let data = provider.sample(Exposure::default());
        assert!(data.cpu_percent.is_none());
        assert!(data.memory_bytes.is_none());
        assert!(data.cpu_temperature_c.is_none());
        assert!(data.gpu_temperature_c.is_none());
        assert!(provider.system.cpus().is_empty());
    }
    #[test]
    fn cpu_is_warmed_up_and_ram_is_reported_in_bytes() {
        let mut provider = HostMetrics::new().unwrap();
        let enabled = Exposure {
            cpu: true,
            memory: true,
            shutdown: false,
            ..Exposure::default()
        };
        let data = provider.sample(enabled);
        assert!(data.cpu_percent.is_none());
        assert_eq!(data.memory_bytes, Some(provider.system.used_memory()));
        std::thread::sleep(
            sysinfo::MINIMUM_CPU_UPDATE_INTERVAL + std::time::Duration::from_millis(10),
        );
        assert!((0.0..=100.0).contains(&provider.sample(enabled).cpu_percent.unwrap()));
        provider.sample(Exposure::default());
        assert!(provider.sample(enabled).cpu_percent.is_none());
    }
}
