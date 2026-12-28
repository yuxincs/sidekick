from homeassistant.components.sensor import SensorDeviceClass, SensorEntity, SensorStateClass
from homeassistant.const import PERCENTAGE, UnitOfInformation, UnitOfTemperature
from homeassistant.helpers import entity_registry as er

from .const import DOMAIN
from .entity import AgentEntity


async def async_setup_entry(hass, entry, async_add_entities):
    coordinator = entry.runtime_data
    # Keep percentage history and thresholds separate from the new data-size sensor.
    legacy_ram = er.async_get(hass).async_get_entity_id("sensor", DOMAIN, f"{entry.unique_id}_memory_percent")
    ram_name = "RAM used" if legacy_ram else "RAM usage"
    async_add_entities(
        [
            CpuUsageSensor(coordinator, "cpu", "cpu_percent", "CPU usage", "mdi:cpu-64-bit"),
            MemorySensor(coordinator, "memory", "memory_bytes", ram_name, "mdi:memory"),
            TemperatureSensor(coordinator, "cpu_temperature", "cpu_temperature_c", "CPU temperature"),
            TemperatureSensor(coordinator, "gpu_temperature", "gpu_temperature_c", "GPU temperature"),
        ]
    )


class MetricSensor(AgentEntity, SensorEntity):
    _attr_state_class = SensorStateClass.MEASUREMENT

    def __init__(self, coordinator, policy, metric, name, icon=None):
        super().__init__(coordinator)
        self._policy = policy
        self._metric = metric
        self._attr_name = name
        self._attr_icon = icon
        self._attr_unique_id = f"{coordinator.entry.unique_id}_{metric}"

    @property
    def available(self):
        return super().available and self.coordinator.data["exposure"][self._policy]

    @property
    def native_value(self):
        data = self.coordinator.data
        if not self.available:
            return None
        return data["metrics"].get(self._metric)


class CpuUsageSensor(MetricSensor):
    _attr_native_unit_of_measurement = PERCENTAGE
    _attr_suggested_display_precision = 2


class OptionalMetricSensor(MetricSensor):
    @property
    def available(self):
        return super().available and self.coordinator.data["metrics"].get(self._metric) is not None


class MemorySensor(OptionalMetricSensor):
    _attr_device_class = SensorDeviceClass.DATA_SIZE
    _attr_native_unit_of_measurement = UnitOfInformation.BYTES
    _attr_suggested_unit_of_measurement = UnitOfInformation.GIGABYTES
    _attr_suggested_display_precision = 2


class TemperatureSensor(OptionalMetricSensor):
    _attr_device_class = SensorDeviceClass.TEMPERATURE
    _attr_native_unit_of_measurement = UnitOfTemperature.CELSIUS
    _attr_suggested_display_precision = 1
