//! `IdentificationInformation` (0x1D01): the car's self-description (spec 02
//! §4.2), decoded into typed fields, with the raw bytes kept for the
//! first-contact log.

use bytes::Bytes;
use carlink_core::CarInfo;
use std::collections::BTreeMap;

use crate::csm::{Message, Param, id};
use crate::features::sentence_name_for_component_id;

/// The car's identification, decoded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CarIdentification {
    /// Parameter 0: name.
    pub name: Option<String>,
    /// Parameter 1: model identifier.
    pub model: Option<String>,
    /// Parameter 2: manufacturer.
    pub manufacturer: Option<String>,
    /// Parameter 3: serial number.
    pub serial: Option<String>,
    /// Parameter 4: firmware version.
    pub firmware: Option<String>,
    /// Parameter 5: hardware version.
    pub hardware: Option<String>,
    /// Parameter 6: ids the car will send to us.
    pub messages_sent_by_accessory: Vec<u16>,
    /// Parameter 7: ids the car accepts from us. This is the send gate.
    pub messages_received_by_accessory: Vec<u16>,
    /// Component 22 is declared (GPS / NMEA).
    pub has_location_component: bool,
    /// Sentence names the location component declares (component 22 flags).
    pub location_sentences: Vec<String>,
    /// Component 21 is declared (vehicle status).
    pub has_vehicle_status_component: bool,
    /// Status ids the component 21 declares (ids 3..=30), in the car's order.
    /// The vehicle status request asks for the declared ones only.
    pub vehicle_status_fields: Vec<u16>,
    /// Parameter 12: the car's current language.
    pub language: Option<String>,
    /// Parameter 8: power providing capability (enum, raw).
    pub power_capability: Option<u8>,
    /// Parameter 9: maximum current the car lets us draw, mA.
    pub max_current_drawn_ma: Option<u16>,
    /// Component 20 is declared (vehicle information).
    pub has_vehicle_info_component: bool,
    /// Component 20 parameter 2: engine types (0 gasoline, 1 diesel, 2 electric, 3 CNG).
    pub engine_types: Vec<u8>,
    /// Component 20 parameter 6: display name of the vehicle.
    pub vehicle_display_name: Option<String>,
    /// USB host transport component (16) declares iAP2 support.
    pub usb_host_supports_iap2: bool,
    /// USB host transport component (16) declares CarPlay support.
    pub usb_host_supports_carplay: bool,
    /// USB host transport component (16) CarPlay interface number.
    pub carplay_interface: Option<u8>,
    /// The raw message bytes as received (first-contact log).
    pub raw: Bytes,
}

impl CarIdentification {
    /// Decodes an `IdentificationInformation` message.
    pub fn parse(msg: &Message) -> Self {
        let mut out = Self {
            name: msg.text_value(0),
            model: msg.text_value(1),
            manufacturer: msg.text_value(2),
            serial: msg.text_value(3),
            firmware: msg.text_value(4),
            hardware: msg.text_value(5),
            raw: msg.raw.clone(),
            ..Self::default()
        };
        out.messages_sent_by_accessory = msg.param(6).map(Param::as_u16_list).unwrap_or_default();
        out.messages_received_by_accessory =
            msg.param(7).map(Param::as_u16_list).unwrap_or_default();
        if let Some(members) = msg.group_value(22) {
            out.has_location_component = true;
            // Sentence flags are the presence of ids 17..=23 inside the group.
            for m in &members {
                if let Some(name) = sentence_name_for_component_id(m.id) {
                    out.location_sentences.push(name.to_string());
                }
            }
        }
        out.language = msg.text_value(12).filter(|s| !s.is_empty());
        out.power_capability = msg.u8_value(8);
        out.max_current_drawn_ma = msg.u16_value(9);
        out.has_vehicle_status_component = msg.has(21);
        if let Some(members) = msg.group_value(21) {
            for m in &members {
                if matches!(m.id, 3..=30) {
                    out.vehicle_status_fields.push(m.id);
                }
            }
        }
        if let Some(members) = msg.group_value(20) {
            out.has_vehicle_info_component = true;
            for m in &members {
                match m.id {
                    2 => out.engine_types.extend(m.as_u8()),
                    6 => out.vehicle_display_name = Some(m.as_text()),
                    _ => {}
                }
            }
        }
        if let Some(members) = msg.group_value(16) {
            for m in &members {
                match m.id {
                    2 => out.usb_host_supports_iap2 = true,
                    3 => out.carplay_interface = m.as_u8(),
                    4 => out.usb_host_supports_carplay = true,
                    _ => {}
                }
            }
        }
        out
    }

    /// `true` when the car declared it will send `message_id`.
    pub fn car_sends(&self, message_id: u16) -> bool {
        self.messages_sent_by_accessory.contains(&message_id)
    }

    /// `true` when the car accepts `message_id` from us. An empty list means
    /// the car restricts nothing.
    pub fn car_accepts(&self, message_id: u16) -> bool {
        self.messages_received_by_accessory.is_empty()
            || self.messages_received_by_accessory.contains(&message_id)
    }

    /// The `carlink-core` view of the car.
    pub fn to_car_info(&self) -> CarInfo {
        let mut extra = BTreeMap::new();
        if let Some(iface) = self.carplay_interface {
            extra.insert("iap2.carplay_interface".to_string(), iface.to_string());
        }
        extra.insert(
            "iap2.carplay_start_listed".to_string(),
            self.car_sends(id::CARPLAY_START_SESSION).to_string(),
        );
        if !self.location_sentences.is_empty() {
            extra.insert(
                "iap2.location_sentences".to_string(),
                self.location_sentences.join(","),
            );
        }
        if !self.vehicle_status_fields.is_empty() {
            extra.insert(
                "iap2.vehicle_status_fields".to_string(),
                join_numbers(&self.vehicle_status_fields),
            );
        }
        if let Some(language) = &self.language {
            extra.insert("iap2.language".to_string(), language.clone());
        }
        if let Some(capability) = self.power_capability {
            extra.insert("iap2.power_capability".to_string(), capability.to_string());
        }
        if let Some(max) = self.max_current_drawn_ma {
            extra.insert("iap2.max_current_drawn_ma".to_string(), max.to_string());
        }
        if !self.engine_types.is_empty() {
            extra.insert(
                "iap2.engine_types".to_string(),
                join_numbers(&self.engine_types),
            );
        }
        if let Some(name) = &self.vehicle_display_name {
            extra.insert("iap2.vehicle_display_name".to_string(), name.clone());
        }
        CarInfo {
            name: self.name.clone(),
            manufacturer: self.manufacturer.clone(),
            model: self.model.clone(),
            firmware: self.firmware.clone(),
            hardware: self.hardware.clone(),
            serial: self.serial.clone(),
            source_version: None,
            right_hand_drive: None,
            extra,
        }
    }
}

/// Comma-separated decimal list, for the `extra` map.
fn join_numbers<T: ToString>(values: &[T]) -> String {
    values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vehicle_status_fields_come_from_component_21() {
        let members = [
            Param::raw(0, &0x0095u16.to_be_bytes()),
            Param::text(1, "VehicleStatus"),
            Param::raw(3, &[]),
            Param::raw(9, &[]),
            Param::raw(18, &[]),
            Param::raw(21, &[]),
            Param::raw(30, &[]),
        ];
        let msg = Message::new(id::IDENTIFICATION_INFORMATION)
            .group(21, &members)
            .unwrap()
            .text(12, "fr")
            .u8(8, 2)
            .u16(9, 2100)
            .group(
                20,
                &[
                    Param::raw(0, &0x0077u16.to_be_bytes()),
                    Param::text(1, "Bronco"),
                    Param::raw(2, &[0]),
                    Param::raw(2, &[2]),
                    Param::text(6, "Bronco Sport"),
                ],
            )
            .unwrap();
        let ident = CarIdentification::parse(&msg);
        // Ids 21 and 30 are kept here; the request only asks for 3..=20.
        assert_eq!(ident.vehicle_status_fields, vec![3, 9, 18, 21, 30]);
        assert_eq!(ident.language.as_deref(), Some("fr"));
        assert_eq!(ident.power_capability, Some(2));
        assert_eq!(ident.max_current_drawn_ma, Some(2100));
        assert!(ident.has_vehicle_info_component);
        assert_eq!(ident.engine_types, vec![0, 2]);
        assert_eq!(ident.vehicle_display_name.as_deref(), Some("Bronco Sport"));
        let info = ident.to_car_info();
        assert_eq!(
            info.extra
                .get("iap2.vehicle_status_fields")
                .map(String::as_str),
            Some("3,9,18,21,30")
        );
        assert_eq!(
            info.extra.get("iap2.language").map(String::as_str),
            Some("fr")
        );
    }

    #[test]
    fn parses_names_lists_and_components() {
        let components = [
            Param::raw(
                16,
                &[
                    0, 6, 0, 0, 0, 0x16, // id 0x0016 (sub 0)
                    0, 9, 0, 1, b'i', b'A', b'P', b'2', 0, // name iAP2 (sub 1)
                    0, 4, 0, 2, // supports iAP2 flag (sub 2)
                    0, 5, 0, 3, 1, // interface number 1 (sub 3)
                    0, 4, 0, 4, // supports CarPlay flag (sub 4)
                ],
            ),
            Param::raw(
                22,
                &[
                    0, 4, 0, 0, // id (sub 0 omitted for brevity)
                    0, 4, 0, 17, // GPGGA
                    0, 4, 0, 20, // PASCD
                ],
            ),
        ];
        let mut msg = Message::new(id::IDENTIFICATION_INFORMATION)
            .text(0, "Ford")
            .text(1, "Bronco")
            .text(2, "Ford")
            .text(3, "SN1")
            .text(4, "1.0")
            .text(5, "H1")
            .u16_list(6, &[0x4301, 0x4E01])
            .u16_list(7, &[0x4300, 0x4E04]);
        for c in components {
            msg.params.push(c.clone());
        }
        let raw_msg = Message {
            raw: msg.encode().unwrap(),
            ..msg
        };
        let ident = CarIdentification::parse(&raw_msg);
        assert_eq!(ident.name.as_deref(), Some("Ford"));
        assert_eq!(ident.model.as_deref(), Some("Bronco"));
        assert!(ident.car_sends(0x4301));
        assert!(ident.car_accepts(0x4E04));
        assert!(!ident.car_accepts(0x1234));
        assert!(ident.has_location_component);
        assert_eq!(
            ident.location_sentences,
            vec!["GPGGA".to_string(), "PASCD".to_string()]
        );
        assert!(ident.usb_host_supports_carplay);
        assert!(ident.usb_host_supports_iap2);
        assert_eq!(ident.carplay_interface, Some(1));
        assert!(!ident.raw.is_empty());
        let info = ident.to_car_info();
        assert_eq!(info.model.as_deref(), Some("Bronco"));
        assert_eq!(
            info.extra.get("iap2.carplay_interface").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn empty_gate_list_accepts_everything() {
        let ident = CarIdentification::default();
        assert!(ident.car_accepts(0xFFFA));
    }
}
