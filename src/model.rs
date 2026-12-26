//! Shared data model: heads as the output manager reports them, and the
//! identity key that config aliases are matched against.

use wayland_client::protocol::wl_output;

/// One mode a head offers. Refresh is in mHz, as the protocol reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
    pub preferred: bool,
}

impl Mode {
    /// `WxH@R.RR`, with a third decimal when the refresh rate needs it, because
    /// two modes can differ only there. `WxH` when no refresh rate is known.
    pub fn text(&self) -> String {
        let (w, h, mhz) = (self.width, self.height, self.refresh_mhz);
        if mhz <= 0 {
            return format!("{w}x{h}");
        }
        let mut text = format!("{w}x{h}@{}.{:03}", mhz / 1000, mhz % 1000);
        if text.ends_with('0') {
            text.pop();
        }
        text
    }
}

/// Output transform, named as in the config and mapped to `wl_output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transform {
    Normal,
    R90,
    R180,
    R270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

/// A transform value as written in the config: an integer rotation
/// (`0`, `90`, `180`, `270`) or a flipped name (`"flipped"`, `"flipped-90"`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformValue<'a> {
    Int(i64),
    Str(&'a str),
}

impl From<i64> for TransformValue<'_> {
    fn from(v: i64) -> Self {
        TransformValue::Int(v)
    }
}

impl<'a> From<&'a str> for TransformValue<'a> {
    fn from(v: &'a str) -> Self {
        TransformValue::Str(v)
    }
}

impl Transform {
    /// Accepts `0, 90, 180, 270` (integers) and `"flipped"`, `"flipped-90"`,
    /// `"flipped-180"`, `"flipped-270"` (strings); anything else is `None`.
    pub fn from_config<'a>(value: impl Into<TransformValue<'a>>) -> Option<Self> {
        match value.into() {
            TransformValue::Int(0) => Some(Transform::Normal),
            TransformValue::Int(90) => Some(Transform::R90),
            TransformValue::Int(180) => Some(Transform::R180),
            TransformValue::Int(270) => Some(Transform::R270),
            TransformValue::Str("flipped") => Some(Transform::Flipped),
            TransformValue::Str("flipped-90") => Some(Transform::Flipped90),
            TransformValue::Str("flipped-180") => Some(Transform::Flipped180),
            TransformValue::Str("flipped-270") => Some(Transform::Flipped270),
            _ => None,
        }
    }

    pub fn to_wl(self) -> wl_output::Transform {
        match self {
            Transform::Normal => wl_output::Transform::Normal,
            Transform::R90 => wl_output::Transform::_90,
            Transform::R180 => wl_output::Transform::_180,
            Transform::R270 => wl_output::Transform::_270,
            Transform::Flipped => wl_output::Transform::Flipped,
            Transform::Flipped90 => wl_output::Transform::Flipped90,
            Transform::Flipped180 => wl_output::Transform::Flipped180,
            Transform::Flipped270 => wl_output::Transform::Flipped270,
        }
    }

    /// `None` for a protocol value this crate does not know
    /// (`wl_output::Transform` is `#[non_exhaustive]`).
    pub fn from_wl(wl: wl_output::Transform) -> Option<Self> {
        match wl {
            wl_output::Transform::Normal => Some(Transform::Normal),
            wl_output::Transform::_90 => Some(Transform::R90),
            wl_output::Transform::_180 => Some(Transform::R180),
            wl_output::Transform::_270 => Some(Transform::R270),
            wl_output::Transform::Flipped => Some(Transform::Flipped),
            wl_output::Transform::Flipped90 => Some(Transform::Flipped90),
            wl_output::Transform::Flipped180 => Some(Transform::Flipped180),
            wl_output::Transform::Flipped270 => Some(Transform::Flipped270),
            _ => None,
        }
    }
}

/// One connected head.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadInfo {
    /// Connector name (`DP-2`, `eDP-1`), from the head's `name` event.
    pub connector: String,
    /// Identity key, see [`head_key`].
    pub key: String,
    pub enabled: bool,
    pub current_mode: Option<Mode>,
    pub modes: Vec<Mode>,
    pub position: (i32, i32),
    pub scale: f64,
    pub transform: Transform,
}

/// Every connected head, sorted by connector.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub heads: Vec<HeadInfo>,
}

impl Snapshot {
    /// Builds a snapshot, sorting the heads by connector.
    pub fn new(mut heads: Vec<HeadInfo>) -> Self {
        heads.sort_by(|a, b| a.connector.cmp(&b.connector));
        Snapshot { heads }
    }
}

/// `make model serial`, the same string as Hyprland's `desc:` without the
/// connector. A missing or empty serial is left out.
pub fn head_key(make: &str, model: &str, serial: Option<&str>) -> String {
    match serial {
        Some(s) if !s.is_empty() => format!("{make} {model} {s}"),
        _ => format!("{make} {model}"),
    }
}

/// Built-in panel connectors: names starting with `eDP` or `LVDS`.
pub fn is_internal_connector(connector: &str) -> bool {
    connector.starts_with("eDP") || connector.starts_with("LVDS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_client::protocol::wl_output;

    #[test]
    fn head_key_omits_missing_serial() {
        assert_eq!(
            head_key("Lenovo Group Limited", "0x40A9", None),
            "Lenovo Group Limited 0x40A9"
        );
        assert_eq!(
            head_key("Lenovo Group Limited", "0x40A9", Some("")),
            "Lenovo Group Limited 0x40A9"
        );
        assert_eq!(
            head_key("Dell Inc.", "DELL S2722DC", Some("ABC1234")),
            "Dell Inc. DELL S2722DC ABC1234"
        );
    }

    #[test]
    fn internal_connector_prefixes() {
        assert!(is_internal_connector("eDP-1"));
        assert!(is_internal_connector("LVDS-1"));
        assert!(!is_internal_connector("DP-2"));
        assert!(!is_internal_connector("HDMI-A-1"));
    }

    #[test]
    fn transform_from_config_values() {
        assert_eq!(Transform::from_config(0), Some(Transform::Normal));
        assert_eq!(Transform::from_config(90), Some(Transform::R90));
        assert_eq!(Transform::from_config(180), Some(Transform::R180));
        assert_eq!(Transform::from_config(270), Some(Transform::R270));
        assert_eq!(Transform::from_config("flipped"), Some(Transform::Flipped));
        assert_eq!(
            Transform::from_config("flipped-90"),
            Some(Transform::Flipped90)
        );
        assert_eq!(
            Transform::from_config("flipped-180"),
            Some(Transform::Flipped180)
        );
        assert_eq!(
            Transform::from_config("flipped-270"),
            Some(Transform::Flipped270)
        );
        assert_eq!(Transform::from_config(45), None);
        assert_eq!(Transform::from_config("90"), None);
        assert_eq!(Transform::from_config("sideways"), None);
    }

    #[test]
    fn transform_wl_round_trip() {
        let all = [
            Transform::Normal,
            Transform::R90,
            Transform::R180,
            Transform::R270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ];
        for t in all {
            assert_eq!(Transform::from_wl(t.to_wl()), Some(t));
        }
        let pairs = [
            (Transform::Normal, wl_output::Transform::Normal),
            (Transform::R90, wl_output::Transform::_90),
            (Transform::R180, wl_output::Transform::_180),
            (Transform::R270, wl_output::Transform::_270),
            (Transform::Flipped, wl_output::Transform::Flipped),
            (Transform::Flipped90, wl_output::Transform::Flipped90),
            (Transform::Flipped180, wl_output::Transform::Flipped180),
            (Transform::Flipped270, wl_output::Transform::Flipped270),
        ];
        for (t, wl) in pairs {
            assert_eq!(t.to_wl(), wl, "{t:?}");
            assert_eq!(Transform::from_wl(wl), Some(t), "{wl:?}");
        }
    }

    #[test]
    fn snapshot_new_sorts_by_connector() {
        let h = |c: &str| HeadInfo {
            connector: c.into(),
            key: "k".into(),
            enabled: true,
            current_mode: None,
            modes: vec![],
            position: (0, 0),
            scale: 1.0,
            transform: Transform::Normal,
        };
        let s = Snapshot::new(vec![h("eDP-1"), h("DP-2"), h("DP-1")]);
        let names: Vec<&str> = s.heads.iter().map(|h| h.connector.as_str()).collect();
        assert_eq!(names, ["DP-1", "DP-2", "eDP-1"]);
    }
}
