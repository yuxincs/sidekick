//! One current reading per chip type. Sensor names and identifiers stay local.
use host_agent_core::{
    config::Exposure,
    protocol::{Metrics, celsius},
};

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "windows", test))]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Request {
    cpu: bool,
    gpu: bool,
}

#[derive(Default, Debug, PartialEq)]
struct Readings {
    cpu: Option<f32>,
    gpu: Option<f32>,
}

pub(super) fn sample(exposure: Exposure, metrics: &mut Metrics) {
    let values = collect(exposure, platform::read);
    metrics.cpu_temperature_c = values.cpu;
    metrics.gpu_temperature_c = values.gpu;
}

fn collect(exposure: Exposure, read: impl FnOnce(Request) -> Readings) -> Readings {
    let request = Request {
        cpu: exposure.cpu_temperature,
        gpu: exposure.gpu_temperature,
    };
    if request.cpu || request.gpu {
        read(request)
    } else {
        Readings::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_does_not_probe_temperatures_and_requests_are_independent() {
        let usage = Exposure {
            cpu: true,
            memory: true,
            ..Exposure::default()
        };
        assert_eq!(
            collect(usage, |_| panic!("unexpected temperature probe")),
            Readings::default()
        );
        for (cpu, gpu) in [(true, false), (false, true), (true, true)] {
            let enabled = Exposure {
                cpu_temperature: cpu,
                gpu_temperature: gpu,
                ..Exposure::default()
            };
            let result = collect(enabled, |request| {
                assert_eq!(request, Request { cpu, gpu });
                Readings {
                    cpu: request.cpu.then_some(42.0),
                    gpu: request.gpu.then_some(51.0),
                }
            });
            assert_eq!(result.cpu.is_some(), cpu);
            assert_eq!(result.gpu.is_some(), gpu);
        }
    }

    #[test]
    #[ignore = "reads the local machine's optional hardware temperature sensors"]
    fn native_temperatures() {
        for (cpu, gpu) in [(true, false), (false, true), (true, true)] {
            let readings = platform::read(Request { cpu, gpu });
            println!("CPU enabled {cpu}, GPU enabled {gpu} — {readings:?} °C");
            assert!(readings.cpu.is_none_or(|v| cpu && celsius(v).is_some()));
            assert!(readings.gpu.is_none_or(|v| gpu && celsius(v).is_some()));
        }
    }
}
