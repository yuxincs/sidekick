use crate::config::Exposure;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u8 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    pub name: String,
    pub os: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Metrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_percent: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_temperature_c: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_temperature_c: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_muted: Option<bool>,
}

/// Ignore firmware placeholders and values outside the range of running chips.
pub fn celsius(value: f32) -> Option<f32> {
    (value > 0.0 && value <= 150.0).then_some(value)
}

impl Metrics {
    pub(crate) fn apply_exposure(&mut self, exposure: Exposure) {
        if !exposure.cpu {
            self.cpu_percent = None;
        }
        if !exposure.memory {
            self.memory_percent = None;
        }
        self.cpu_temperature_c = self
            .cpu_temperature_c
            .filter(|_| exposure.cpu_temperature)
            .and_then(celsius);
        self.gpu_temperature_c = self
            .gpu_temperature_c
            .filter(|_| exposure.gpu_temperature)
            .and_then(celsius);
        if !exposure.audio {
            self.audio_muted = None;
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub protocol: u8,
    pub device: Identity,
    pub exposure: Exposure,
    pub metrics: Metrics,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientMessage {
    Action {
        id: String,
        action: String,
        expires_at: u64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Snapshot {
        data: Snapshot,
    },
    ActionResult {
        id: String,
        success: bool,
        error: Option<String>,
    },
    Error {
        error: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_temperature_never_reaches_the_wire_or_hides_a_good_reading() {
        for invalid in [f32::NAN, f32::INFINITY, -5.0, 0.0, 151.0] {
            let mut metrics = Metrics {
                cpu_temperature_c: Some(invalid),
                gpu_temperature_c: Some(105.0),
                ..Metrics::default()
            };
            metrics.apply_exposure(Exposure {
                cpu_temperature: true,
                gpu_temperature: true,
                ..Exposure::default()
            });
            assert_eq!(
                serde_json::to_value(metrics).unwrap(),
                serde_json::json!({"gpu_temperature_c": 105.0})
            );
        }
    }
}
