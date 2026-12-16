use super::celsius;
use std::collections::BTreeMap;

#[cfg(target_os = "windows")]
pub(super) fn read(request: super::Request) -> super::Readings {
    super::Readings {
        cpu: request.cpu.then(native::cpu).flatten(),
        gpu: request.gpu.then(native::gpu).flatten(),
    }
}

fn gpu_celsius(tenths: u32) -> Option<f32> {
    celsius(tenths as f32 / 10.0)
}

// Prefer a package or die reading per socket. Distances to TjMax, AMD's
// offset-adjusted Tctl and motherboard sensors can also be called temperatures.
fn cpu_celsius(sensors: impl IntoIterator<Item = (String, String, f32)>) -> Option<f32> {
    let mut sockets = BTreeMap::new();
    for (parent, name, value) in sensors {
        let Some(value) = celsius(value) else {
            continue;
        };
        let (package, core) = sockets.entry(parent).or_insert((None, None));
        let numbered_core = name
            .strip_prefix("CPU Core #")
            .is_some_and(|index| index.parse::<u32>().is_ok());
        let target = match name.as_str() {
            "CPU Package" | "Core (Tdie)" | "Core (Tctl/Tdie)" => package,
            "CPU Core" | "Core Max" | "CCDs Max (Tdie)" => core,
            _ if numbered_core => core,
            _ => continue,
        };
        *target = Some(target.map_or(value, |current| value.max(current)));
    }
    sockets
        .into_values()
        .filter_map(|(package, core)| package.or(core))
        .reduce(f32::max)
}

#[cfg(target_os = "windows")]
#[expect(unsafe_code, reason = "Read local WMI sensors and WDDM adapter data")]
mod native {
    use super::{cpu_celsius, gpu_celsius};
    use std::{
        ptr,
        time::{Duration, Instant},
    };
    use windows::{
        Wdk::Graphics::Direct3D::{
            D3DKMT_ADAPTER_PERFDATA, D3DKMT_ADAPTERINFO, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2,
            D3DKMT_PHYSICAL_ADAPTER_COUNT, D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter,
            D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERPERFDATA,
            KMTQAITYPE_PHYSICALADAPTERCOUNT,
        },
        Win32::System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
            },
            Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE},
            Variant::VARIANT,
            Wmi::{
                IWbemClassObject, IWbemLocator, WBEM_FLAG_CONNECT_USE_MAX_WAIT,
                WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WbemLocator,
            },
        },
        core::{BSTR, Result, w},
    };

    pub(super) fn gpu() -> Option<f32> {
        let mut list = D3DKMT_ENUMADAPTERS2::default();
        // SAFETY: The first call uses a null array to obtain capacity. The
        // second writes into that many initialized, live adapter records.
        let adapters = unsafe {
            if D3DKMTEnumAdapters2(&mut list).is_err() || list.NumAdapters == 0 {
                return None;
            }
            let mut adapters = vec![D3DKMT_ADAPTERINFO::default(); list.NumAdapters as usize];
            list.pAdapters = adapters.as_mut_ptr();
            if D3DKMTEnumAdapters2(&mut list).is_err() {
                return None;
            }
            adapters
        };
        let mut hottest = None;
        for adapter in adapters.into_iter().take(list.NumAdapters as usize) {
            let handle = adapter.hAdapter;
            // A linked display adapter can contain multiple physical GPUs.
            let mut count = D3DKMT_PHYSICAL_ADAPTER_COUNT::default();
            // SAFETY: Enumeration opened this handle. The mutable count
            // buffer matches the query type and outlives the call.
            let status = unsafe {
                D3DKMTQueryAdapterInfo(&mut D3DKMT_QUERYADAPTERINFO {
                    hAdapter: handle,
                    Type: KMTQAITYPE_PHYSICALADAPTERCOUNT,
                    pPrivateDriverData: ptr::from_mut(&mut count).cast(),
                    PrivateDriverDataSize: size_of::<D3DKMT_PHYSICAL_ADAPTER_COUNT>() as u32,
                })
            };
            let devices = if status.is_ok() { count.Count } else { 1 };
            for index in 0..devices {
                let mut perf = D3DKMT_ADAPTER_PERFDATA {
                    PhysicalAdapterIndex: index,
                    ..Default::default()
                };
                // SAFETY: The handle is still open and the writable stack
                // buffer has the layout and size required by ADAPTERPERFDATA.
                let status = unsafe {
                    D3DKMTQueryAdapterInfo(&mut D3DKMT_QUERYADAPTERINFO {
                        hAdapter: handle,
                        Type: KMTQAITYPE_ADAPTERPERFDATA,
                        pPrivateDriverData: ptr::from_mut(&mut perf).cast(),
                        PrivateDriverDataSize: size_of::<D3DKMT_ADAPTER_PERFDATA>() as u32,
                    })
                };
                if status.is_ok()
                    && let Some(value) = gpu_celsius(perf.Temperature)
                {
                    hottest = Some(hottest.map_or(value, |current| value.max(current)));
                }
            }
            // SAFETY: Close each enumerated handle once, even on query failure.
            unsafe {
                let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: handle });
            }
        }
        hottest
    }

    pub(super) fn cpu() -> Option<f32> {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // SAFETY: Balance successful initialization on this same thread
                // after the locator and its interface references have dropped.
                unsafe { CoUninitialize() }
            }
        }
        // SAFETY: The guard below balances successful initialization on
        // this sampling thread, including if creating the locator fails.
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            return None;
        }
        let _apartment = Apartment;
        // SAFETY: Use a registered class with no aggregation. The locator
        // remains in the calling apartment and drops before its guard.
        let locator = unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }.ok()?;
        [r"ROOT\LibreHardwareMonitor", r"ROOT\OpenHardwareMonitor"]
            .into_iter()
            .find_map(|path| query_cpu(&locator, path))
    }

    fn query_cpu(locator: &IWbemLocator, path: &str) -> Option<f32> {
        // Only ask local providers for CPU sensors. Generic ACPI thermal
        // zones may refer to the board, battery, or case.
        const QUERY: &str = "SELECT Parent, Name, Value FROM Sensor WHERE SensorType='Temperature' \
            AND (Parent LIKE '/intelcpu/%' OR Parent LIKE '/amdcpu/%' OR Parent LIKE '/cpu/%')";
        let empty = BSTR::new();
        // SAFETY: The caller holds the COM apartment alive. All strings and
        // interfaces outlive the synchronous calls. Use the current local
        // identity and no optional context.
        let rows = unsafe {
            let service = locator
                .ConnectServer(
                    &path.into(),
                    &empty,
                    &empty,
                    &empty,
                    WBEM_FLAG_CONNECT_USE_MAX_WAIT.0,
                    &empty,
                    None,
                )
                .ok()?;
            CoSetProxyBlanket(
                &service,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                None,
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
            .ok()?;
            service
                .ExecQuery(
                    &"WQL".into(),
                    &QUERY.into(),
                    WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                    None,
                )
                .ok()?
        };
        let started = Instant::now();
        let sensors = std::iter::from_fn(|| {
            let remaining = Duration::from_millis(500).checked_sub(started.elapsed())?;
            let mut row = [None];
            let mut returned = 0;
            // SAFETY: Next receives a one-element output slice and a valid
            // count pointer. The enumerator stays in the calling apartment.
            let status =
                unsafe { rows.Next(remaining.as_millis() as i32, &mut row, &mut returned) };
            if status.is_err() || returned == 0 {
                return None;
            }
            row[0].take()
        });
        cpu_celsius(sensors.filter_map(|row| sensor(&row).ok()))
    }

    fn sensor(row: &IWbemClassObject) -> Result<(String, String, f32)> {
        let mut parent = VARIANT::default();
        let mut name = VARIANT::default();
        let mut value = VARIANT::default();
        // SAFETY: Each property name is a terminated wide literal. The live
        // row writes to a distinct initialized VARIANT, cleared on drop.
        unsafe {
            row.Get(w!("Parent"), 0, &mut parent, None, None)?;
            row.Get(w!("Name"), 0, &mut name, None, None)?;
            row.Get(w!("Value"), 0, &mut value, None, None)?;
        }
        Ok((
            BSTR::try_from(&parent)?.display().to_string(),
            BSTR::try_from(&name)?.display().to_string(),
            f64::try_from(&value)? as f32,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wddm_reports_tenths_and_zero_is_unavailable() {
        assert_eq!(gpu_celsius(633), Some(63.3));
        assert_eq!(gpu_celsius(0), None);
        assert_eq!(gpu_celsius(u32::MAX), None);
    }

    #[test]
    fn prefers_package_or_die_per_socket_then_hottest_core() {
        let intel = |name: &str, value| ("/intelcpu/0".into(), name.to_owned(), value);
        let amd = |name: &str, value| ("/amdcpu/0".into(), name.to_owned(), value);
        assert_eq!(
            cpu_celsius([
                intel("CPU Core #1", 80.0),
                intel("CPU Package", 61.0),
                amd("Core (Tdie)", 63.5),
                amd("Core (Tctl)", 83.5),
            ]),
            Some(63.5)
        );
        assert_eq!(
            cpu_celsius([
                intel("CPU Package", 0.0),
                intel("CPU Core #1", 50.0),
                intel("CPU Core #2", 52.0),
                intel("CPU Core #2 Distance to TjMax", 62.0),
            ]),
            Some(52.0)
        );
        assert_eq!(cpu_celsius([amd("Core (Tctl/Tdie)", 58.5)]), Some(58.5));
        assert_eq!(cpu_celsius([intel("Core Average", 34.0)]), None);
    }
}
