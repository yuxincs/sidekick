//! AppleSMC exposes different temperature keys on different Macs.
use super::{Readings, Request, celsius};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Chip {
    Cpu,
    Gpu,
}

fn chip(key: [u8; 4]) -> Option<Chip> {
    match &key {
        // Apple silicon performance/efficiency cores and GPU clusters.
        [b'T', b'p' | b'e', _, _] => Some(Chip::Cpu),
        [b'T', b'g', _, _] => Some(Chip::Gpu),
        // Intel Macs expose PECI and die/diode keys. Skip proximity sensors.
        b"TCXC" | b"TCXc" | [b'T', b'C', b'0'..=b'9', b'D' | b'd'] => Some(Chip::Cpu),
        [b'T', b'G', b'0'..=b'9', b'D' | b'd'] => Some(Chip::Gpu),
        _ => None,
    }
}

fn decode(format: [u8; 4], data: [u8; 4]) -> Option<f32> {
    match &format {
        b"flt " => {
            let value = f32::from_le_bytes(data);
            // Parked Apple silicon clusters can return a fixed 40 or a
            // near-zero calibration value instead of a live temperature.
            (value >= 15.0 && value != 40.0)
                .then_some(value)
                .and_then(celsius)
        }
        b"sp78" => celsius(i16::from_be_bytes([data[0], data[1]]) as f32 / 256.0),
        _ => None,
    }
}

pub(super) fn read(request: Request) -> Readings {
    // Only cache the machine's key directory. Reopen the connection after
    // each interval so a failed read or sleep cannot leave a stale handle.
    static KEYS: OnceLock<Vec<smc::Key>> = OnceLock::new();
    let mut readings = Readings::default();
    let Some(smc) = smc::Connection::open() else {
        return readings;
    };
    if KEYS.get().is_none()
        && let Some(keys) = smc.temperature_keys()
    {
        let _ = KEYS.set(keys);
    }
    for key in KEYS.get().into_iter().flatten() {
        let slot = match key.chip {
            Chip::Cpu if request.cpu => &mut readings.cpu,
            Chip::Gpu if request.gpu => &mut readings.gpu,
            _ => continue,
        };
        if let Some(value) = smc.temperature(key) {
            *slot = Some(slot.map_or(value, |other| value.max(other)));
        }
    }
    readings
}

#[expect(unsafe_code, reason = "Read-only AppleSMC user client via IOKit")]
mod smc {
    use super::{Chip, chip, decode};
    use objc2_io_kit::{
        IOConnectCallStructMethod, IOObjectRelease, IOServiceClose, IOServiceGetMatchingService,
        IOServiceMatching, IOServiceOpen, io_connect_t,
    };
    use std::ptr;

    pub(super) struct Connection(io_connect_t);
    pub(super) struct Key {
        pub(super) chip: Chip,
        id: u32,
        format: [u8; 4],
        size: u32,
    }

    // AppleSMC's fixed SMCKeyData ABI. Represent unused fields and padding
    // explicitly so every input byte is initialized before crossing into IOKit.
    #[repr(C)]
    #[derive(Default)]
    struct Packet {
        key: u32,
        version_and_limits: [u8; 24],
        size: u32,
        format: u32,
        attributes: [u8; 4],
        result: u8,
        status: u8,
        command: u8,
        padding: u8,
        index: u32,
        bytes: [u8; 32],
    }
    const _: () = assert!(size_of::<Packet>() == 80);
    const READ_BYTES: u8 = 5;
    const KEY_AT_INDEX: u8 = 8;
    const KEY_INFO: u8 = 9;

    impl Connection {
        pub(super) fn open() -> Option<Self> {
            // SAFETY: The class name is a static C string. The matching
            // dictionary is transferred to IOKit and the service is released
            // exactly once after IOServiceOpen writes to a live output port.
            unsafe {
                let matching = IOServiceMatching(c"AppleSMC".as_ptr())?;
                // A null main port selects the default on macOS 11 as well.
                let service = IOServiceGetMatchingService(
                    libc::MACH_PORT_NULL as _,
                    Some((&matching).into()),
                );
                if service == 0 {
                    return None;
                }
                let mut port = 0;
                #[allow(deprecated)]
                let status = IOServiceOpen(service, libc::mach_task_self(), 0, &mut port);
                IOObjectRelease(service);
                if status == 0 && port != 0 {
                    Some(Self(port))
                } else {
                    None
                }
            }
        }

        fn call(&self, input: Packet) -> Option<Packet> {
            let mut output = Packet::default();
            let mut size = size_of::<Packet>();
            // SAFETY: The connection is live until Drop. Selector 2 uses
            // distinct, initialized 80-byte request and response buffers.
            // The synchronous call cannot retain these stack pointers.
            let status = unsafe {
                IOConnectCallStructMethod(
                    self.0,
                    2,
                    ptr::from_ref(&input).cast(),
                    size,
                    ptr::from_mut(&mut output).cast(),
                    &mut size,
                )
            };
            (status == 0 && size == size_of::<Packet>() && output.result == 0).then_some(output)
        }

        fn read(&self, key: u32, size: u32) -> Option<[u8; 4]> {
            let output = self.call(Packet {
                key,
                size,
                command: READ_BYTES,
                ..Packet::default()
            })?;
            output.bytes[..4].try_into().ok()
        }

        pub(super) fn temperature_keys(&self) -> Option<Vec<Key>> {
            let count = u32::from_be_bytes(self.read(u32::from_be_bytes(*b"#KEY"), 4)?);
            if !(1..=16384).contains(&count) {
                return None;
            }
            let mut keys = vec![];
            for index in 0..count {
                let id = self
                    .call(Packet {
                        index,
                        command: KEY_AT_INDEX,
                        ..Packet::default()
                    })?
                    .key;
                let Some(chip) = chip(id.to_be_bytes()) else {
                    continue;
                };
                let Some(info) = self.call(Packet {
                    key: id,
                    command: KEY_INFO,
                    ..Packet::default()
                }) else {
                    continue;
                };
                let format = info.format.to_be_bytes();
                if matches!((&format, info.size), (b"flt ", 4) | (b"sp78", 2)) {
                    keys.push(Key {
                        chip,
                        id,
                        format,
                        size: info.size,
                    });
                }
            }
            Some(keys)
        }

        pub(super) fn temperature(&self, key: &Key) -> Option<f32> {
            decode(key.format, self.read(key.id, key.size)?)
        }
    }

    impl Drop for Connection {
        fn drop(&mut self) {
            IOServiceClose(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_die_keys_and_rejects_unrelated_smc_values() {
        for key in [*b"Tp01", *b"Te0S", *b"TCXC", *b"TC0D"] {
            assert_eq!(chip(key), Some(Chip::Cpu));
        }
        for key in [*b"Tg1k", *b"TG0D"] {
            assert_eq!(chip(key), Some(Chip::Gpu));
        }
        for key in [*b"TC0P", *b"TG0P", *b"TB0T", *b"Tf06", *b"TH0A"] {
            assert_eq!(chip(key), None);
        }
    }

    #[test]
    fn decodes_fixed_point_and_float_without_parked_cluster_values() {
        assert_eq!(decode(*b"sp78", [40, 128, 0, 0]), Some(40.5));
        assert_eq!(decode(*b"flt ", 56.25f32.to_le_bytes()), Some(56.25));
        for invalid in [0.0, 2.5, 40.0, 255.0, f32::NAN] {
            assert_eq!(decode(*b"flt ", invalid.to_le_bytes()), None);
        }
        assert_eq!(decode(*b"ui32", [0; 4]), None);
    }
}
