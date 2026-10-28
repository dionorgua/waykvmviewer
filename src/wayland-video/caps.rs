use gstreamer::{self as gst, prelude::*};

/// Formats caps for logs without GStreamer type annotations.
pub fn format_caps(caps: &gst::CapsRef) -> String {
    caps.iter_with_features()
        .map(|(mode, features)| format_structure(mode, features))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn format_structure(mode: &gst::StructureRef, features: &gst::CapsFeaturesRef) -> String {
    let mut text = format!("{}({features})", mode.name());
    for (name, value) in mode.iter() {
        text.push_str(&format!(", {name}={}", format_value(value)));
    }
    text
}

fn format_value(value: &gst::glib::Value) -> String {
    if let Ok(values) = value.get::<gst::List>() {
        let items = values
            .iter()
            .map(|value| format_value(value))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{{{items}}}")
    } else {
        value
            .serialize()
            .map_or_else(|_| "?".into(), |value| value.into())
    }
}
