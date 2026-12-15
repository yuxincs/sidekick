//! Read only known on-chip sensors. Generic ACPI and motherboard channels
//! cannot reliably be attributed to a particular processor.
use super::{Readings, Request, celsius};
use std::{fs, path::Path};

pub(super) fn read(request: Request) -> Readings {
    let readings = read_at(Path::new("/sys/class"), request);
    #[cfg(target_os = "linux")]
    if request.gpu
        && let Some(value) = nvidia()
    {
        return Readings {
            gpu: Some(readings.gpu.map_or(value, |other| value.max(other))),
            ..readings
        };
    }
    readings
}

// NVIDIA's proprietary driver may only expose GPU temperatures via NVML.
// Load the driver library on demand, without linking the app to its presence.
#[cfg(target_os = "linux")]
fn nvidia() -> Option<f32> {
    use nvml_wrapper::{Nvml, enum_wrappers::device::TemperatureSensor};
    if !Path::new("/dev/nvidiactl").exists() {
        return None;
    }
    let nvml = Nvml::init().ok()?;
    (0..nvml.device_count().ok()?)
        .filter_map(|index| {
            let gpu = nvml.device_by_index(index).ok()?;
            celsius(gpu.temperature(TemperatureSensor::Gpu).ok()? as f32)
        })
        .reduce(f32::max)
}

fn read_at(root: &Path, request: Request) -> Readings {
    let mut result = Readings::default();
    if !request.cpu && !request.gpu {
        return result;
    }
    // Re-enumerate on each sample so hotplug and driver reloads need no cache.
    for entry in entries(&root.join("hwmon")) {
        let device = entry.path();
        let Ok(name) = fs::read_to_string(device.join("name")) else {
            continue;
        };
        let (slot, reading) = match name.trim() {
            "coretemp" if request.cpu => (
                &mut result.cpu,
                input(&device, "temp1").or_else(|| hottest_core(&device, "Core ")),
            ),
            "k10temp" if request.cpu => (&mut result.cpu, amd_cpu(&device)),
            // These drivers expose the GPU package or edge on channel 1.
            // Other channels can measure VRAM, the hotspot or the PCIe link.
            "amdgpu" | "radeon" | "nouveau" | "i915" | "xe" | "nvidia" if request.gpu => {
                (&mut result.gpu, gpu(&device))
            }
            _ => continue,
        };
        if let Some(value) = reading {
            *slot = Some(slot.map_or(value, |old| old.max(value)));
        }
    }
    if request.cpu && result.cpu.is_none() {
        result.cpu = entries(&root.join("thermal"))
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("thermal_zone")
            })
            .filter_map(|entry| {
                let zone = entry.path();
                let kind = fs::read_to_string(zone.join("type")).ok()?;
                match kind.trim() {
                    "x86_pkg_temp" | "cpu-thermal" | "cpu_thermal" => {
                        millidegrees(&zone.join("temp"))
                    }
                    _ => None,
                }
            })
            .reduce(f32::max);
    }
    result
}

fn entries(path: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
}

fn gpu(device: &Path) -> Option<f32> {
    if let Ok(label) = fs::read_to_string(device.join("temp1_label"))
        && !matches!(
            label.trim().to_ascii_lowercase().as_str(),
            "edge" | "pkg" | "gpu" | "core" | "gpu core"
        )
    {
        return None;
    }
    input(device, "temp1")
}

fn amd_cpu(device: &Path) -> Option<f32> {
    // Prefer Tdie. Without a separate die channel, Zen labels the reading
    // Tctl. On older chips the unlabelled Tctl is a relative control value.
    let package = if device.join("temp2_input").exists() {
        input(device, "temp2")
    } else if fs::read_to_string(device.join("temp1_label")).is_ok_and(|s| s.trim() == "Tctl") {
        input(device, "temp1")
    } else {
        None
    };
    package.or_else(|| hottest_core(device, "Tccd"))
}

fn hottest_core(device: &Path, prefix: &str) -> Option<f32> {
    entries(device)
        .filter_map(|entry| {
            let file = entry.file_name();
            let channel = file.to_str()?.strip_suffix("_label")?;
            channel.strip_prefix("temp")?.parse::<u32>().ok()?;
            let label = fs::read_to_string(entry.path()).ok()?;
            label.trim().strip_prefix(prefix)?.parse::<u32>().ok()?;
            input(device, channel)
        })
        .reduce(f32::max)
}

fn input(device: &Path, channel: &str) -> Option<f32> {
    for (attribute, expected) in [("fault", "0"), ("enable", "1")] {
        match fs::read_to_string(device.join(format!("{channel}_{attribute}"))) {
            Ok(value) if value.trim() == expected => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    millidegrees(&device.join(format!("{channel}_input")))
}

fn millidegrees(path: &Path) -> Option<f32> {
    let raw = fs::read_to_string(path).ok()?.trim().parse::<i32>().ok()?;
    celsius(raw as f32 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: Request = Request {
        cpu: true,
        gpu: true,
    };

    const CPU_ONLY: Request = Request { gpu: false, ..BOTH };
    const GPU_ONLY: Request = Request { cpu: false, ..BOTH };

    fn files(root: &Path, directory: &str, attributes: &[(&str, &str)]) {
        let dir = root.join(directory);
        fs::create_dir_all(&dir).unwrap();
        for (name, value) in attributes {
            fs::write(dir.join(name), format!("{value}\n")).unwrap();
        }
    }

    #[test]
    fn independent_permissions_and_primary_channels_across_devices() {
        assert_eq!(read(Request::default()), Readings::default());
        let sys = tempfile::tempdir().unwrap();
        let root = sys.path();
        files(
            root,
            "hwmon/hwmon0",
            &[
                ("name", "coretemp"),
                ("temp1_input", "53750"),
                ("temp1_label", "Package id 0"),
                ("temp2_input", "67000"),
                ("temp2_label", "Core 0"),
                ("temp1_crit", "105000"),
            ],
        );
        files(
            root,
            "hwmon/hwmon1",
            &[
                ("name", "amdgpu"),
                ("temp1_input", "61250"),
                ("temp1_label", "edge"),
                ("temp2_input", "86000"),
                ("temp2_label", "junction"),
                ("temp3_input", "96000"),
                ("temp3_label", "mem"),
            ],
        );
        files(
            root,
            "hwmon/hwmon2",
            &[("name", "nouveau"), ("temp1_input", "63000")],
        );
        files(
            root,
            "hwmon/hwmon3",
            &[("name", "nvme"), ("temp1_input", "90000")],
        );
        files(
            root,
            "hwmon/hwmon4",
            &[("name", "coretemp"), ("temp1_input", "48000")],
        );
        assert_eq!(
            read_at(root, CPU_ONLY),
            Readings {
                cpu: Some(53.75),
                gpu: None
            }
        );
        assert_eq!(
            read_at(root, GPU_ONLY),
            Readings {
                cpu: None,
                gpu: Some(63.0)
            }
        );
        fs::remove_dir_all(root.join("hwmon/hwmon2")).unwrap();
        files(root, "hwmon/hwmon0", &[("temp1_fault", "1")]);
        assert_eq!(
            read_at(root, BOTH),
            Readings {
                cpu: Some(67.0),
                gpu: Some(61.25)
            }
        );
    }

    #[test]
    fn amd_prefers_die_over_offset_control_and_ccd_sensors() {
        let sys = tempfile::tempdir().unwrap();
        let root = sys.path();
        files(
            root,
            "hwmon/hwmon0",
            &[("name", "k10temp"), ("temp1_input", "71000")],
        );
        assert_eq!(read_at(root, BOTH).cpu, None);
        files(root, "hwmon/hwmon0", &[("temp1_label", "Tctl")]);
        assert_eq!(read_at(root, BOTH).cpu, Some(71.0));
        files(
            root,
            "hwmon/hwmon0",
            &[
                ("temp2_input", "51000"),
                ("temp2_label", "Tdie"),
                ("temp3_input", "56000"),
                ("temp3_label", "Tccd1"),
            ],
        );
        assert_eq!(read_at(root, BOTH).cpu, Some(51.0));
        files(root, "hwmon/hwmon0", &[("temp2_enable", "0")]);
        assert_eq!(read_at(root, BOTH).cpu, Some(56.0));
    }

    #[test]
    fn invalid_or_disappearing_channels_do_not_leak_stale_values() {
        let sys = tempfile::tempdir().unwrap();
        let root = sys.path();
        assert_eq!(read_at(root, BOTH), Readings::default());
        files(
            root,
            "thermal/thermal_zone0",
            &[("type", "acpitz"), ("temp", "81000")],
        );
        files(
            root,
            "hwmon/hwmon0",
            &[("name", "xe"), ("temp1_input", "46000")],
        );
        assert_eq!(
            read_at(root, BOTH),
            Readings {
                cpu: None,
                gpu: Some(46.0)
            }
        );
        for invalid in ["0", "-1", "bad", "150001"] {
            files(root, "hwmon/hwmon0", &[("temp1_input", invalid)]);
            assert_eq!(read_at(root, BOTH), Readings::default());
        }
        files(
            root,
            "hwmon/hwmon0",
            &[("temp1_label", "vram"), ("temp1_input", "70000")],
        );
        assert_eq!(read_at(root, BOTH).gpu, None);
        files(
            root,
            "thermal/thermal_zone1",
            &[("type", "cpu-thermal"), ("temp", "42000")],
        );
        assert_eq!(read_at(root, BOTH).cpu, Some(42.0));
        assert_eq!(read_at(root, GPU_ONLY).cpu, None);
    }
}
