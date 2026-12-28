use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// An input device as sway reports it: identifier, type and libinput
/// settings.
#[derive(Clone, Debug, PartialEq)]
struct Device {
    identifier: String,
    input_type: String,
    libinput: Map<String, Value>,
}

impl Device {
    /// The device a GET_INPUTS object or an input event describes.
    fn from_json(input: &Value) -> Option<Device> {
        Some(Device {
            identifier: input["identifier"].as_str()?.to_string(),
            input_type: input["type"].as_str()?.to_string(),
            libinput: input["libinput"].as_object().cloned().unwrap_or_default(),
        })
    }

    /// Whether `self` and `other` are the same device node. sway reports no
    /// node of its own, and several nodes can share an identifier (a mouse
    /// with a relative and an absolute node), so nodes are told apart by
    /// the settings they support, which sway lists in full for each node.
    /// sway configures devices by identifier, so nodes alike in all three
    /// get the same commands.
    fn same_node(&self, other: &Device) -> bool {
        self.identifier == other.identifier
            && self.input_type == other.input_type
            && self.libinput.keys().eq(other.libinput.keys())
    }
}

/// A libinput setting that every device of a type now agrees on, and that
/// differs from what they agreed on before.
#[derive(Debug, PartialEq)]
pub struct Change {
    /// The devices' type, as sway reports it ("pointer", "touchpad").
    pub input_type: String,
    /// The setting, named as in sway's GET_INPUTS reply ("accel_speed").
    pub setting: String,
    pub value: Value,
}

/// The libinput settings of sway's input devices. Several devices can
/// share an identifier (a mouse with a relative and an absolute node, a
/// receiver for several devices), so they are kept in a list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SwayState(Vec<Device>);

impl SwayState {
    /// The state of the devices in a GET_INPUTS reply.
    pub fn from_inputs(inputs: Vec<Value>) -> SwayState {
        SwayState(inputs.iter().filter_map(Device::from_json).collect())
    }

    fn node_mut(&mut self, device: &Device) -> Option<&mut Device> {
        self.0.iter_mut().find(|d| d.same_node(device))
    }

    /// Take `input`, from an input event, as the device's state now; a
    /// device not known yet is added. The settings that changed: what the
    /// device had before for each setting `input` reports differently.
    pub fn update(&mut self, input: &Value) -> Map<String, Value> {
        let Some(device) = Device::from_json(input) else {
            return Map::new();
        };
        match self.node_mut(&device) {
            Some(known) => {
                let changed = device
                    .libinput
                    .iter()
                    .filter(|(setting, value)| known.libinput.get(*setting) != Some(*value))
                    .map(|(setting, value)| (setting.clone(), value.clone()))
                    .collect();
                *known = device;
                changed
            }
            None => {
                let changed = device.libinput.clone();
                self.0.push(device);
                changed
            }
        }
    }

    /// Set `settings` on the device node `input` describes, leaving its
    /// other settings as they are.
    pub fn set(&mut self, input: &Value, settings: &Map<String, Value>) {
        let Some(device) = Device::from_json(input) else {
            return;
        };
        match self.node_mut(&device) {
            Some(known) => known.libinput.extend(settings.clone()),
            None => self.0.push(device),
        }
    }

    /// Whether the device node `input` describes is one of these.
    pub fn contains(&self, input: &Value) -> bool {
        Device::from_json(input).is_some_and(|device| self.0.iter().any(|d| d.same_node(&device)))
    }

    /// Forget the device node `input` describes, which sway reports as
    /// removed.
    pub fn remove(&mut self, input: &Value) {
        if let Some(device) = Device::from_json(input) {
            if let Some(index) = self.0.iter().position(|d| d.same_node(&device)) {
                self.0.remove(index);
            }
        }
    }

    fn identifiers(&self, input_type: &str) -> Vec<&str> {
        let mut identifiers: Vec<&str> = self
            .0
            .iter()
            .filter(|d| d.input_type == input_type)
            .map(|d| d.identifier.as_str())
            .collect();
        identifiers.sort_unstable();
        identifiers
    }

    /// The settings on which all devices of `input_type` that have them
    /// agree. GSettings has one value for all devices of a type, so a
    /// setting that differs between devices has none. sway leaves out the
    /// settings a device lacks (an absolute pointer has no acceleration, a
    /// touchpad without tapping has no tap settings), so such a device
    /// doesn't count; a null is read the same way.
    fn common_settings(&self, input_type: &str) -> BTreeMap<&str, &Value> {
        let mut common: BTreeMap<&str, Option<&Value>> = BTreeMap::new();
        for device in self.0.iter().filter(|d| d.input_type == input_type) {
            for (setting, value) in device.libinput.iter().filter(|(_, v)| !v.is_null()) {
                common
                    .entry(setting)
                    .and_modify(|agreed| {
                        if *agreed != Some(value) {
                            *agreed = None;
                        }
                    })
                    .or_insert(Some(value));
            }
        }
        common
            .into_iter()
            .filter_map(|(setting, value)| Some((setting, value?)))
            .collect()
    }

    /// The settings, by device type, that every device of the type changed
    /// to between `self` and `new`: what a user does with `swaymsg input
    /// type:...` or by configuring their only device. Types whose devices
    /// differ in between are left out, since a device that was just plugged
    /// in is no change the user made.
    pub fn changes(&self, new: &SwayState) -> Vec<Change> {
        let types: BTreeSet<&str> = new.0.iter().map(|d| d.input_type.as_str()).collect();
        let mut changes = Vec::new();
        for input_type in types {
            if self.identifiers(input_type) != new.identifiers(input_type) {
                continue;
            }
            let old = self.common_settings(input_type);
            for (setting, value) in new.common_settings(input_type) {
                if old.get(setting) != Some(&value) {
                    changes.push(Change {
                        input_type: input_type.to_string(),
                        setting: setting.to_string(),
                        value: value.clone(),
                    });
                }
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::{Change, SwayState};
    use serde_json::{json, Value};

    fn device(identifier: &str, input_type: &str, libinput: Value) -> Value {
        json!({"identifier": identifier, "type": input_type, "libinput": libinput})
    }

    fn state(devices: &[Value]) -> SwayState {
        SwayState::from_inputs(devices.to_vec())
    }

    fn change(input_type: &str, setting: &str, value: Value) -> Change {
        Change {
            input_type: input_type.to_string(),
            setting: setting.to_string(),
            value,
        }
    }

    #[test]
    fn a_change_to_every_device_of_a_type_is_reported() {
        let old = state(&[
            device(
                "1:1:Pad",
                "touchpad",
                json!({"tap": "disabled", "dwt": "enabled"}),
            ),
            device(
                "2:2:Mouse",
                "pointer",
                json!({"natural_scroll": "disabled"}),
            ),
        ]);
        let new = state(&[
            device(
                "1:1:Pad",
                "touchpad",
                json!({"tap": "enabled", "dwt": "enabled"}),
            ),
            device(
                "2:2:Mouse",
                "pointer",
                json!({"natural_scroll": "disabled"}),
            ),
        ]);
        assert_eq!(
            old.changes(&new),
            [change("touchpad", "tap", json!("enabled"))]
        );
        assert!(new.changes(&new).is_empty());
    }

    #[test]
    fn a_change_to_one_of_several_devices_is_not_reported() {
        let mice = |second: &str| {
            state(&[
                device("1:1:A", "pointer", json!({"left_handed": "disabled"})),
                device("2:2:B", "pointer", json!({"left_handed": second})),
            ])
        };
        assert!(mice("disabled").changes(&mice("enabled")).is_empty());
        // When the devices agree again, their common value is reported.
        assert_eq!(
            mice("enabled").changes(&mice("disabled")),
            [change("pointer", "left_handed", json!("disabled"))]
        );
    }

    /// Agreement is per type and per setting: two touchpads that disagree on
    /// tapping still have a common speed, and a mouse is no touchpad.
    #[test]
    fn agreement_is_per_type_and_setting() {
        let devices = |second_tap: &str, speed: f64| {
            state(&[
                device(
                    "1:1:Pad",
                    "touchpad",
                    json!({"tap": "enabled", "accel_speed": speed}),
                ),
                device(
                    "2:2:Pad",
                    "touchpad",
                    json!({"tap": second_tap, "accel_speed": speed}),
                ),
                device("3:3:Mouse", "pointer", json!({"accel_speed": 0.0})),
            ])
        };
        assert_eq!(
            devices("disabled", 0.0).changes(&devices("disabled", 0.5)),
            [change("touchpad", "accel_speed", json!(0.5))]
        );
    }

    #[test]
    fn devices_plugged_in_or_out_are_not_changes() {
        let one = state(&[device("1:1:A", "pointer", json!({"accel_speed": 0.5}))]);
        let two = state(&[
            device("1:1:A", "pointer", json!({"accel_speed": 0.5})),
            device("2:2:B", "pointer", json!({"accel_speed": 0.0})),
        ]);
        let other = state(&[device("2:2:B", "pointer", json!({"accel_speed": 0.0}))]);
        assert!(SwayState::default().changes(&one).is_empty());
        assert!(one.changes(&two).is_empty());
        assert!(two.changes(&other).is_empty());
        assert!(one.changes(&other).is_empty());
    }

    #[test]
    fn devices_sharing_an_identifier_are_all_kept() {
        let mouse = |relative: &str, absolute: &str| {
            state(&[
                device(
                    "2:19:VMMouse",
                    "pointer",
                    json!({"natural_scroll": relative}),
                ),
                device(
                    "2:19:VMMouse",
                    "pointer",
                    json!({"natural_scroll": absolute}),
                ),
            ])
        };
        let one_node = state(&[device(
            "2:19:VMMouse",
            "pointer",
            json!({"natural_scroll": "enabled"}),
        )]);
        assert!(mouse("disabled", "disabled")
            .changes(&mouse("enabled", "disabled"))
            .is_empty());
        assert_eq!(
            mouse("disabled", "disabled").changes(&mouse("enabled", "enabled")),
            [change("pointer", "natural_scroll", json!("enabled"))]
        );
        assert!(mouse("disabled", "disabled").changes(&one_node).is_empty());
    }

    /// sway 1.11 leaves out what a device can't do: VMware's absolute mouse
    /// node has no `accel_speed`, while its relative node, with the same
    /// identifier, has one.
    #[test]
    fn devices_without_a_setting_do_not_count() {
        let pointers = |speed: f64| {
            state(&[
                device(
                    "2:19:VMMouse",
                    "pointer",
                    json!({"natural_scroll": "disabled"}),
                ),
                device(
                    "2:19:VMMouse",
                    "pointer",
                    json!({"accel_speed": speed, "natural_scroll": "disabled"}),
                ),
            ])
        };
        assert_eq!(
            pointers(0.0).changes(&pointers(0.5)),
            [change("pointer", "accel_speed", json!(0.5))]
        );
    }

    #[test]
    fn settings_reported_as_null_count_as_left_out() {
        let pointers = |speed: f64| {
            state(&[
                device("1:1:Mouse", "pointer", json!({"accel_speed": speed})),
                device("2:2:Absolute", "pointer", json!({"accel_speed": null})),
            ])
        };
        assert_eq!(
            pointers(0.0).changes(&pointers(0.25)),
            [change("pointer", "accel_speed", json!(0.25))]
        );
    }

    /// An event's device replaces the node it describes and tells which of
    /// its settings changed; a node sharing the identifier but supporting
    /// other settings is left alone.
    #[test]
    fn an_event_updates_its_node_and_reports_what_changed() {
        let relative = |speed: f64, scroll: &str| {
            device(
                "2:19:VMMouse",
                "pointer",
                json!({"accel_speed": speed, "natural_scroll": scroll}),
            )
        };
        let absolute =
            |scroll: &str| device("2:19:VMMouse", "pointer", json!({"natural_scroll": scroll}));
        let mut known = state(&[relative(0.0, "disabled"), absolute("disabled")]);
        let changed = known.update(&relative(0.5, "disabled"));
        assert_eq!(Value::Object(changed), json!({"accel_speed": 0.5}));
        assert_eq!(
            known,
            state(&[relative(0.5, "disabled"), absolute("disabled")])
        );
        let changed = known.update(&absolute("enabled"));
        assert_eq!(Value::Object(changed), json!({"natural_scroll": "enabled"}));
        assert_eq!(
            known,
            state(&[relative(0.5, "disabled"), absolute("enabled")])
        );
        assert!(known.update(&absolute("enabled")).is_empty());
    }

    /// The daemon's own change is set on the baseline without the changes
    /// the user made to other settings of the same device.
    #[test]
    fn setting_some_settings_keeps_the_others() {
        let pad = |tap: &str, speed: f64| {
            device(
                "1:1:Pad",
                "touchpad",
                json!({"tap": tap, "accel_speed": speed}),
            )
        };
        let mut known = state(&[pad("disabled", 0.0)]);
        let mut latest = known.clone();
        // The user enables tapping; then the daemon sets the speed.
        latest.update(&pad("enabled", 0.0));
        let own = latest.update(&pad("enabled", 0.5));
        assert_eq!(Value::Object(own.clone()), json!({"accel_speed": 0.5}));
        known.set(&pad("enabled", 0.5), &own);
        assert_eq!(known, state(&[pad("disabled", 0.5)]));
        assert_eq!(
            known.changes(&latest),
            [change("touchpad", "tap", json!("enabled"))]
        );
    }

    #[test]
    fn added_and_removed_devices_join_and_leave_the_state() {
        let a = device("1:1:A", "pointer", json!({"accel_speed": 0.5}));
        let b = device("2:2:B", "pointer", json!({"accel_speed": 0.0}));
        let mut known = state(std::slice::from_ref(&a));
        assert_eq!(Value::Object(known.update(&b)), json!({"accel_speed": 0.0}));
        assert_eq!(known, state(&[a.clone(), b.clone()]));
        known.remove(&a);
        assert_eq!(known, state(&[b]));
        known.remove(&a);
        known.set(&a, &serde_json::Map::new());
        assert_eq!(known.identifiers("pointer"), ["1:1:A", "2:2:B"]);
    }

    #[test]
    fn devices_without_identifier_or_libinput_are_tolerated() {
        let new = state(&[
            json!({"name": "no identifier", "type": "keyboard"}),
            device("0:0:wlr_virtual_keyboard_v1", "keyboard", Value::Null),
        ]);
        assert!(SwayState::default().changes(&new).is_empty());
    }
}
