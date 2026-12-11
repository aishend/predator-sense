//! Which of Acer's outputs (speakers, headphones, external) the default PipeWire sink is, from `pw-dump` data.
//!
//! Event-driven: `pw-dump --monitor` prints every change, nothing is polled.

use crate::{headphones::Route, oem::Output};
use serde_json::Value;
use std::collections::BTreeMap;

/// The PipeWire objects seen so far, by id.
#[derive(Default)]
pub struct Graph {
    objects: BTreeMap<u64, Value>,
}

/// An object's properties: under `info` for nodes and devices, at the top for metadata objects.
fn props(o: &Value) -> &Value {
    match &o["info"]["props"] {
        Value::Null => &o["props"],
        p => p,
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

impl Graph {
    /// Apply one `pw-dump` update: a list of objects, `info: null` for removed ones. Fields an update leaves
    /// out keep their earlier value.
    pub fn update(&mut self, batch: &Value) {
        for o in batch.as_array().into_iter().flatten() {
            let Some(id) = o["id"].as_u64() else { continue };
            if o.get("info").is_some_and(Value::is_null) && o.get("metadata").is_none() {
                self.objects.remove(&id);
                continue;
            }
            match self.objects.get_mut(&id) {
                Some(old) => merge(old, o),
                None => {
                    self.objects.insert(id, o.clone());
                }
            }
        }
    }

    fn node_named(&self, name: &str) -> Option<(u64, &Value)> {
        self.objects
            .iter()
            .find(|(_, o)| o["type"].as_str().is_some_and(|t| t.ends_with(":Node")) && str_of(props(o), "node.name") == name)
            .map(|(id, o)| (*id, o))
    }

    /// Id of the node called `name`.
    pub fn node_id(&self, name: &str) -> Option<u64> {
        self.node_named(name).map(|(id, _)| id)
    }

    /// Name of the default sink, from the "default" metadata.
    pub fn default_sink(&self) -> Option<String> {
        let meta = self.objects.values().find(|o| {
            o["type"].as_str().is_some_and(|t| t.ends_with(":Metadata")) && str_of(props(o), "metadata.name") == "default"
        })?;
        let entry = meta["metadata"].as_array()?.iter().rev().find(|e| e["subject"] == 0 && e["key"] == "default.audio.sink")?;
        let value = &entry["value"];
        let name = match value {
            Value::String(s) => serde_json::from_str::<Value>(s).ok()?["name"].as_str()?.to_owned(),
            v => v["name"].as_str()?.to_owned(),
        };
        Some(name)
    }

    /// Name of the node the node called `from` plays into, from its links.
    pub fn linked_to(&self, from: &str) -> Option<String> {
        let from = self.node_id(from)?;
        let to = self.objects.values().find_map(|o| {
            (o["type"].as_str().is_some_and(|t| t.ends_with(":Link")) && o["info"]["output-node-id"].as_u64() == Some(from))
                .then(|| o["info"]["input-node-id"].as_u64())
                .flatten()
        })?;
        Some(str_of(props(self.objects.get(&to)?), "node.name").to_owned()).filter(|n| !n.is_empty())
    }

    /// The device sink the filter called `filter` plays into by default: the default sink, or, when the user
    /// picked the filter itself as the default (it is listed among the outputs), the sink its output is
    /// linked to.
    pub fn sink_behind(&self, filter: &str) -> Option<String> {
        let d = self.default_sink()?;
        if d == filter { self.linked_to(&format!("{filter}.output")) } else { Some(d) }
    }

    /// Acer's output for the default sink. `None` while unknown (no default yet, or it is not a device).
    pub fn output(&self) -> Option<Output> {
        self.output_of(&self.default_sink()?)
    }

    /// Acer's output for the sink called `sink`.
    pub fn output_of(&self, sink: &str) -> Option<Output> {
        self.sink(sink).map(|(o, _)| o)
    }

    /// Acer's output for the default sink and how it is connected.
    pub fn default_output(&self) -> Option<(Output, Route)> {
        self.sink(&self.default_sink()?)
    }

    /// Acer's output for the sink called `sink`, and how it is connected (which DTS headphone profile fits).
    pub fn sink(&self, sink: &str) -> Option<(Output, Route)> {
        let (_, node) = self.node_named(sink)?;
        let p = props(node);
        let device = p["device.id"].as_u64().and_then(|id| self.objects.get(&id));
        let active_route = device.and_then(|d| {
            let index = p["card.profile.device"].as_u64();
            d["info"]["params"]["Route"]
                .as_array()?
                .iter()
                .find(|r| r["direction"] == "Output" && (index.is_none() || r["device"].as_u64() == index))
                .map(|r| str_of(r, "name").to_owned())
        });
        // A virtual sink (another filter, a null sink) says nothing about the speakers or headphones.
        if device.is_none() && p["device.api"].is_null() {
            return None;
        }
        Some((classify(p, device.map(props), active_route.as_deref()), connection(p, device.map(props))))
    }
}

/// `update` replaces whole top-level fields: that is how `pw-dump` reports a changed object.
fn merge(old: &mut Value, new: &Value) {
    if let (Some(o), Some(n)) = (old.as_object_mut(), new.as_object()) {
        for (k, v) in n {
            if k == "info" && v.is_object() && o.get("info").is_some_and(Value::is_object) {
                merge(o.get_mut("info").unwrap(), v);
            } else {
                o.insert(k.clone(), v.clone());
            }
        }
    }
}

fn has(s: &str, words: &[&str]) -> bool {
    let s = s.to_ascii_lowercase();
    words.iter().any(|w| s.contains(w))
}

/// How a sink node is connected, from its and its device's properties.
pub fn connection(node: &Value, device: Option<&Value>) -> Route {
    let empty = Value::Null;
    let dev = device.unwrap_or(&empty);
    let api = [str_of(node, "device.api"), str_of(dev, "device.api")];
    if api.contains(&"bluez5") {
        Route::Bluetooth
    } else if api.contains(&"usb") || str_of(dev, "device.bus") == "usb" || str_of(node, "device.bus") == "usb" {
        Route::Usb
    } else {
        Route::Wired
    }
}

/// Acer's output for a sink node: its properties, its device's properties and the device's active route.
pub fn classify(node: &Value, device: Option<&Value>, route: Option<&str>) -> Output {
    let empty = Value::Null;
    let dev = device.unwrap_or(&empty);
    let api = str_of(node, "device.api");
    let api = if api.is_empty() { str_of(dev, "device.api") } else { api };
    let form = format!("{} {}", str_of(node, "device.form-factor"), str_of(dev, "device.form-factor"));
    if api == "bluez5" {
        // Earbuds and headsets get Acer's headphone tuning; Bluetooth speakers the external one.
        return if has(&form, &["headset", "headphone", "hands-free", "handsfree", "earbud"]) || form.trim().is_empty() {
            Output::Headphones
        } else {
            Output::External
        };
    }
    let names = format!("{} {} {}", str_of(node, "node.name"), str_of(node, "node.description"), route.unwrap_or(""));
    if has(&names, &["hdmi", "displayport", "iec958", "spdif"]) || str_of(dev, "device.bus") == "usb" || api == "usb" {
        return Output::External;
    }
    if has(&form, &["headphone", "headset"]) || has(&names, &["headphone", "headset"]) {
        return Output::Headphones;
    }
    if has(&names, &["speaker"]) || form.contains("internal") {
        return Output::Speakers;
    }
    Output::External
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CARD: u64 = 61;

    fn metadata(sink: &str) -> Value {
        // As pw-dump prints it: properties at the top, no info.
        json!({ "id": 31, "type": "PipeWire:Interface:Metadata", "props": { "metadata.name": "default" }, "info": null,
                "metadata": [ { "subject": 0, "key": "default.audio.sink", "type": "Spa:String:JSON",
                                "value": { "name": sink } } ] })
    }

    fn node(id: u64, props: Value) -> Value {
        json!({ "id": id, "type": "PipeWire:Interface:Node", "info": { "props": props } })
    }

    fn card(route: &str, index: u64) -> Value {
        json!({ "id": CARD, "type": "PipeWire:Interface:Device",
                "info": { "props": { "device.api": "alsa", "device.bus": "pci", "media.class": "Audio/Device" },
                          "params": { "Route": [ { "name": "[In] Mic1", "device": 2, "direction": "Input" },
                                                 { "name": route, "device": index, "direction": "Output" } ] } } })
    }

    fn graph(objects: Vec<Value>) -> Graph {
        let mut g = Graph::default();
        g.update(&Value::Array(objects));
        g
    }

    const SPK: &str = "alsa_output.pci-0000_00_1f.3-platform-skl_hda_dsp_generic.HiFi__Speaker__sink";
    const HP: &str = "alsa_output.pci-0000_00_1f.3-platform-skl_hda_dsp_generic.HiFi__Headphones__sink";

    fn internal(name: &str) -> Value {
        node(71, json!({ "node.name": name, "media.class": "Audio/Sink", "device.id": CARD, "device.api": "alsa", "card.profile.device": 0 }))
    }

    #[test]
    fn internal_speakers() {
        let g = graph(vec![metadata(SPK), card("[Out] Speaker", 0), internal(SPK)]);
        assert_eq!(g.default_sink().as_deref(), Some(SPK));
        assert_eq!(g.output(), Some(Output::Speakers));
    }

    #[test]
    fn headphone_jack_by_node_and_by_route() {
        let g = graph(vec![metadata(HP), card("[Out] Headphones", 0), internal(HP)]);
        assert_eq!(g.output(), Some(Output::Headphones));
        // Without UCM the node keeps one name and only the active route changes.
        let analog = "alsa_output.pci-0000_00_1f.3.analog-stereo";
        let g = graph(vec![metadata(analog), card("analog-output-headphones", 0), internal(analog)]);
        assert_eq!(g.output(), Some(Output::Headphones));
        let g = graph(vec![metadata(analog), card("analog-output-speaker", 0), internal(analog)]);
        assert_eq!(g.output(), Some(Output::Speakers));
    }

    #[test]
    fn plugging_headphones_updates_the_route() {
        let analog = "alsa_output.pci-0000_00_1f.3.analog-stereo";
        let mut g = graph(vec![metadata(analog), card("analog-output-speaker", 0), internal(analog)]);
        assert_eq!(g.output(), Some(Output::Speakers));
        g.update(&json!([card("analog-output-headphones", 0)]));
        assert_eq!(g.output(), Some(Output::Headphones));
    }

    #[test]
    fn bluetooth_earbuds_and_speakers() {
        let bt = |form: &str| {
            node(123, json!({ "node.name": "bluez_output.00_11_22_33_44_55.1", "media.class": "Audio/Sink",
                               "device.api": "bluez5", "device.form-factor": form }))
        };
        for form in ["headset", "headphone", "hands-free", ""] {
            let g = graph(vec![metadata("bluez_output.00_11_22_33_44_55.1"), bt(form)]);
            assert_eq!(g.output(), Some(Output::Headphones), "{form}");
        }
        for form in ["speaker", "car", "hifi"] {
            let g = graph(vec![metadata("bluez_output.00_11_22_33_44_55.1"), bt(form)]);
            assert_eq!(g.output(), Some(Output::External), "{form}");
        }
    }

    #[test]
    fn hdmi_and_usb_are_external() {
        let hdmi = "alsa_output.pci-0000_01_00.1.hdmi-stereo";
        let g = graph(vec![metadata(hdmi), node(86, json!({ "node.name": hdmi, "device.api": "alsa" }))]);
        assert_eq!(g.output(), Some(Output::External));
        let usb = "alsa_output.usb-Some_DAC-00.analog-stereo";
        let dev = json!({ "id": 90, "type": "PipeWire:Interface:Device", "info": { "props": { "device.bus": "usb" } } });
        let g = graph(vec![metadata(usb), dev, node(91, json!({ "node.name": usb, "device.api": "alsa", "device.id": 90 }))]);
        assert_eq!(g.output(), Some(Output::External));
    }

    #[test]
    fn connection_of_the_sink() {
        let g = graph(vec![metadata(HP), card("[Out] Headphones", 0), internal(HP)]);
        assert_eq!(g.default_output(), Some((Output::Headphones, Route::Wired)));
        let bt = "bluez_output.00_11_22_33_44_55.1";
        let g = graph(vec![metadata(bt), node(123, json!({ "node.name": bt, "device.api": "bluez5", "device.form-factor": "headset" }))]);
        assert_eq!(g.default_output(), Some((Output::Headphones, Route::Bluetooth)));
        let usb = "alsa_output.usb-Headset-00.analog-stereo";
        let dev = json!({ "id": 90, "type": "PipeWire:Interface:Device", "info": { "props": { "device.bus": "usb" } } });
        let g = graph(vec![metadata(usb), dev, node(91, json!({ "node.name": usb, "device.api": "alsa", "device.id": 90 }))]);
        assert_eq!(g.default_output().map(|(_, r)| r), Some(Route::Usb));
    }

    #[test]
    fn filter_chosen_as_default_is_followed_to_its_device() {
        let filter = node(127, json!({ "node.name": "predator_dts", "media.class": "Audio/Sink" }));
        let out = node(128, json!({ "node.name": "predator_dts.output" }));
        let link = json!({ "id": 200, "type": "PipeWire:Interface:Link", "info": { "output-node-id": 128, "input-node-id": 71 } });
        let g = graph(vec![metadata("predator_dts"), card("[Out] Headphones", 0), internal(HP), filter, out.clone(), link]);
        assert_eq!(g.sink_behind("predator_dts").as_deref(), Some(HP));
        // Not linked yet: unknown.
        let g = graph(vec![metadata("predator_dts"), internal(HP), out]);
        assert_eq!(g.sink_behind("predator_dts"), None);
        // Another default: that one.
        let g = graph(vec![metadata(SPK), internal(SPK)]);
        assert_eq!(g.sink_behind("predator_dts").as_deref(), Some(SPK));
    }

    #[test]
    fn virtual_or_unknown_default_gives_nothing() {
        let g = graph(vec![metadata("acerultrax_sink"), node(35, json!({ "node.name": "acerultrax_sink", "media.class": "Audio/Sink" }))]);
        assert_eq!(g.output(), None);
        assert_eq!(graph(vec![metadata("gone")]).output(), None);
        assert_eq!(graph(vec![internal(SPK)]).output(), None, "no default sink yet");
    }

    #[test]
    fn metadata_value_as_string_and_latest_entry_wins() {
        let mut m = metadata(SPK);
        m["metadata"] = json!([
            { "subject": 0, "key": "default.audio.sink", "value": "{\"name\":\"old\"}" },
            { "subject": 0, "key": "default.audio.source", "value": { "name": "mic" } },
            { "subject": 0, "key": "default.audio.sink", "value": format!("{{\"name\":\"{SPK}\"}}") },
        ]);
        let g = graph(vec![m]);
        assert_eq!(g.default_sink().as_deref(), Some(SPK));
    }

    #[test]
    fn removed_objects_are_forgotten() {
        let mut g = graph(vec![metadata(SPK), card("[Out] Speaker", 0), internal(SPK)]);
        assert_eq!(g.node_id(SPK), Some(71));
        g.update(&json!([{ "id": 71, "info": null }]));
        assert_eq!(g.node_id(SPK), None);
        assert_eq!(g.output(), None);
    }

    #[test]
    fn junk_updates_are_ignored() {
        let mut g = Graph::default();
        g.update(&json!({ "not": "a list" }));
        g.update(&json!([1, "x", { "no id": true }]));
        assert_eq!(g.default_sink(), None);
    }
}
