//! Forward-compatible capability reads and strict writes (host interface contract).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ErrorCode, HostError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Windows,
    Linux,
    #[serde(other, skip_serializing)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirewallMethod {
    WindowsFirewall,
    Ufw,
    None,
    #[serde(other, skip_serializing)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    Systemd,
    None,
    #[serde(other, skip_serializing)]
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFeatures {
    pub firewall_method: FirewallMethod,
    pub game_console_window: bool,
    pub cpu_pinning: bool,
    pub elevation: bool,
    pub certificate_store: bool,
    pub service_manager: ServiceManager,
    pub unattended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityLimits {
    pub request_body_bytes: u64,
    pub connections: u32,
    pub event_queue_capacity: u32,
    pub stream_history_lines: u32,
}

/// Wire names are camelCase like `/api/v1`; enum values stay snake_case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityDocument {
    pub protocol_major: u32,
    pub protocol_minor: u32,
    pub host_id: String,
    pub app_version: String,
    pub commit: String,
    pub os: HostOs,
    pub zone_name: String,
    pub utc_offset_seconds: i32,
    pub operations: BTreeMap<String, u32>,
    pub limits: CapabilityLimits,
    pub features: HostFeatures,
}

impl CapabilityDocument {
    /// Read using the client's operation catalog. Unknown operations may have
    /// a wire shape the client cannot decode.
    pub fn parse_for_read(json: &str, known_operations: &[&str]) -> Result<Self, HostError> {
        Self::parse(json, known_operations, false)
    }

    /// Validate input to a writer against its supported fields and operation catalog.
    pub fn parse_for_write(json: &str, known_operations: &[&str]) -> Result<Self, HostError> {
        Self::parse(json, known_operations, true)
    }

    fn parse(json: &str, known_operations: &[&str], strict: bool) -> Result<Self, HostError> {
        let mut value: Value = serde_json::from_str(json).map_err(|error| HostError::new(ErrorCode::UnknownField, error.to_string()))?;
        let mut unknown = Vec::new();
        if strict {
            unknown_fields(
                &value,
                "",
                &[
                    "protocolMajor",
                    "protocolMinor",
                    "hostId",
                    "appVersion",
                    "commit",
                    "os",
                    "zoneName",
                    "utcOffsetSeconds",
                    "operations",
                    "limits",
                    "features",
                ],
                &mut unknown,
            );
            unknown_fields(
                &value["limits"],
                "limits.",
                &["requestBodyBytes", "connections", "eventQueueCapacity", "streamHistoryLines"],
                &mut unknown,
            );
            unknown_fields(
                &value["features"],
                "features.",
                &[
                    "firewallMethod",
                    "gameConsoleWindow",
                    "cpuPinning",
                    "elevation",
                    "certificateStore",
                    "serviceManager",
                    "unattended",
                ],
                &mut unknown,
            );
        }
        if let Some(operations) = value.get_mut("operations").and_then(Value::as_object_mut) {
            operations.retain(|operation, _| {
                let known = known_operations.contains(&operation.as_str());
                if !known && strict {
                    unknown.push(format!("operations.{operation}"));
                }
                known
            });
        }
        let document: Self = match serde_json::from_value(value) {
            Ok(document) => document,
            Err(error) => {
                return Err(HostError::new(ErrorCode::UnknownField, error.to_string()).with_fields(unknown));
            }
        };
        if strict {
            if document.os == HostOs::Other {
                unknown.push("os".into());
            }
            if document.features.firewall_method == FirewallMethod::Other {
                unknown.push("features.firewallMethod".into());
            }
            if document.features.service_manager == ServiceManager::Other {
                unknown.push("features.serviceManager".into());
            }
            if !unknown.is_empty() {
                unknown.sort_unstable();
                return Err(HostError::new(ErrorCode::UnknownField, "Unknown capability fields or values").with_fields(unknown));
            }
        }
        Ok(document)
    }
}

fn unknown_fields(value: &Value, prefix: &str, known: &[&str], unknown: &mut Vec<String>) {
    if let Some(object) = value.as_object() {
        unknown.extend(
            object
                .keys()
                .filter(|key| !known.contains(&key.as_str()))
                .map(|key| format!("{prefix}{key}")),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::error::ErrorCode;
    use serde_json::{json, Value};

    const KNOWN: &[&str] = &["restartCountdownMinutes"];

    fn document() -> Value {
        json!({
            "protocolMajor": 1,
            "protocolMinor": 2,
            "hostId": "host-1",
            "appVersion": "0.2.0",
            "commit": "example",
            "os": "linux",
            "zoneName": "Australia/Brisbane",
            "utcOffsetSeconds": 36000,
            "operations": { "restartCountdownMinutes": 1 },
            "limits": {
                "requestBodyBytes": 65536,
                "connections": 32,
                "eventQueueCapacity": 16,
                "streamHistoryLines": 100
            },
            "features": {
                "firewallMethod": "ufw",
                "gameConsoleWindow": false,
                "cpuPinning": true,
                "elevation": false,
                "certificateStore": false,
                "serviceManager": "systemd",
                "unattended": true
            }
        })
    }

    #[test]
    fn capabilities_round_trip_with_versions_zone_limits_and_features() {
        let value = document();
        let strict = CapabilityDocument::parse_for_write(&value.to_string(), KNOWN).unwrap();
        assert_eq!(strict.operations["restartCountdownMinutes"], 1);
        assert_eq!(strict.utc_offset_seconds, 36000);
        assert_eq!(strict.os, HostOs::Linux);
        assert!(!strict.features.game_console_window);
        assert_eq!(serde_json::to_value(&strict).unwrap(), value);
        assert_eq!(CapabilityDocument::parse_for_read(&value.to_string(), KNOWN).unwrap(), strict);
    }

    #[test]
    fn capability_reader_ignores_unknown_fields_operations_and_enum_values() {
        let mut incoming = document();
        incoming["future"] = json!(true);
        incoming["operations"]["future"] = json!({"future_version":1});
        incoming["limits"]["future"] = json!(2);
        incoming["features"]["future"] = json!(false);
        incoming["os"] = json!("future-os");
        incoming["features"]["firewallMethod"] = json!("future-firewall");
        incoming["features"]["serviceManager"] = json!("future-service-manager");
        let read = CapabilityDocument::parse_for_read(&incoming.to_string(), KNOWN).unwrap();
        assert_eq!(read.os, HostOs::Other);
        assert_eq!(read.features.firewall_method, FirewallMethod::Other);
        assert_eq!(read.features.service_manager, ServiceManager::Other);
        assert_eq!(read.operations, BTreeMap::from([("restartCountdownMinutes".into(), 1)]));
        assert!(serde_json::to_value(read).is_err());
    }

    #[test]
    fn capability_writer_refuses_unknown_fields_operations_and_enum_values() {
        let mut incoming = document();
        incoming["future"] = json!(true);
        incoming["operations"]["future"] = json!({"future_version":1});
        incoming["limits"]["future"] = json!(2);
        incoming["features"]["future"] = json!(false);
        incoming["os"] = json!("future-os");
        incoming["features"]["firewallMethod"] = json!("future-firewall");
        incoming["features"]["serviceManager"] = json!("future-service-manager");
        let error = CapabilityDocument::parse_for_write(&incoming.to_string(), KNOWN).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnknownField);
        assert_eq!(
            error.fields,
            [
                "features.firewallMethod",
                "features.future",
                "features.serviceManager",
                "future",
                "limits.future",
                "operations.future",
                "os"
            ]
        );
    }
}
