//! Which scales Hyprland keeps for a mode, and how a scale is written.
//!
//! Hyprland (0.57.2, `CMonitor::applyMonitorRule`) keeps a scale when the
//! mode's width and height divided by it are whole numbers. It changes any
//! other to a multiple of 1/120 near it. A layout with such a scale would
//! never be shown as it was asked for.

use crate::model::Mode;

/// Two scales this close are equal: the protocol carries a scale in steps of
/// 1/256, so 1.6 comes back as 1.6015625. The scales that Hyprland looks for
/// are 1/120 apart, so this stays unambiguous.
pub const TOLERANCE: f64 = 1.0 / 256.0;

const STEPS: f64 = 120.0;
/// Hyprland looks at fewer steps than this, up and down.
const SEARCH_END: i32 = 90;

/// Hyprland takes 0.1 or less as "automatic", and the protocol ends the
/// connection of a client that sends less than 0.1 or more than 10.
pub fn in_range(scale: f64) -> bool {
    scale > 0.1 && scale <= 10.0
}

/// The scale Hyprland uses for `mode` when it is asked for `asked`, or `None`
/// if it finds none and takes one of its own. Hyprland still shows the result
/// after the protocol has cut it to 1/256.
pub fn nearest_valid(asked: f64, mode: &Mode) -> Option<f64> {
    let valid = |scale: f64| in_range(scale) && divides(mode, scale);
    if as_sent(asked) == asked && valid(asked) {
        return Some(asked);
    }
    let nearest = (asked * STEPS).round();
    let step = |by: i32| Some((nearest + f64::from(by)) / STEPS).filter(|&s| valid(s));
    let found = step(0).or_else(|| (1..SEARCH_END).find_map(|i| step(i).or_else(|| step(-i))))?;
    // Hyprland corrects what it gets back to `found`, unless that fits too:
    // 20/120 arrives as 42/256, and both divide 1680x1050.
    let sent = as_sent(found);
    Some(if valid(sent) { sent } else { found })
}

/// `scale` in the protocol's steps of 1/256. The Wayland library cuts the
/// rest off, it does not round.
fn as_sent(scale: f64) -> f64 {
    (scale * 256.0).trunc() / 256.0
}

/// Compares floats exactly because Hyprland does. A rounding error makes it
/// refuse some scales that fit, such as 125/120 for 1600x900, and use others.
fn divides(mode: &Mode, scale: f64) -> bool {
    [mode.width, mode.height].into_iter().all(|pixels| {
        let logical = f64::from(pixels) / scale;
        logical == logical.round()
    })
}

/// The scale to put into a config, so that `mode` gets the one it has now.
/// Hyprland may use one that fits only in 1/256, such as 0.390625 for 800x600.
pub(crate) fn saved_text(live: f64, mode: &Mode) -> String {
    match nearest_valid(live, mode) {
        Some(fits) if fits == live => format!("{live:?}"),
        Some(fits) => scale_text(fits),
        None => scale_text(live),
    }
}

/// A live scale as one would write it. It is rounded to 1/256 on the wire:
/// the 1/120 step that is rounded to it, where the compositor's own scales
/// are (1.6 for 1.6015625), or the live scale if there is none.
pub(crate) fn scale_text(live: f64) -> String {
    let step = (live * 120.0).round() / 120.0;
    if (step * 256.0).round() != (live * 256.0).round() {
        return format!("{live:?}");
    }
    // Four decimals are enough to stay on the same 1/256.
    let text = format!("{step:.4}");
    let text = text.trim_end_matches('0');
    if text.ends_with('.') {
        format!("{text}0")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [(i32, i32); 43] = [
        (640, 480),
        (800, 600),
        (1024, 768),
        (1280, 720),
        (1280, 800),
        (1280, 1024),
        (1360, 768),
        (1366, 768),
        (1440, 900),
        (1600, 900),
        (1600, 1200),
        (1680, 1050),
        (1920, 1080),
        (1920, 1200),
        (2048, 1152),
        (2160, 1440),
        (2240, 1400),
        (2256, 1504),
        (2400, 1600),
        (2560, 1080),
        (2560, 1440),
        (2560, 1600),
        (2736, 1824),
        (2880, 1620),
        (2880, 1800),
        (2880, 1920),
        (3000, 2000),
        (3072, 1920),
        (3200, 1800),
        (3200, 2000),
        (3440, 1440),
        (3456, 2160),
        (3840, 1080),
        (3840, 1200),
        (3840, 1600),
        (3840, 2160),
        (3840, 2400),
        (5120, 1440),
        (5120, 2160),
        (5120, 2880),
        (6016, 3384),
        (7680, 2160),
        (7680, 4320),
    ];

    fn mode((width, height): (i32, i32)) -> Mode {
        Mode {
            width,
            height,
            refresh_mhz: 60000,
            preferred: true,
        }
    }

    /// What Hyprland's own code does with a scale in 1/256: the scale it
    /// reports afterwards, also in 1/256. `None`: it takes its default.
    fn hyprland(wire: i32, (w, h): (i32, i32)) -> Option<i32> {
        assert!((26..=2560).contains(&wire), "{wire} is out of range");
        let whole = |scale: f64| {
            let (x, y) = (f64::from(w) / scale, f64::from(h) / scale);
            x == x.round() && y == y.round()
        };
        let mut used = wire as f32 / 256.0;
        if !whole(f64::from(used)) {
            let search = (f64::from(used) * 120.0).round() as f32;
            let at = |step: f32| f64::from(step) / 120.0;
            let mut found = whole(at(search)).then(|| at(search));
            for i in 1..90 {
                let (up, down) = (at(search + i as f32), at(search - i as f32));
                found = found.or(whole(up).then_some(up));
                found = found.or(whole(down).then_some(down));
            }
            used = found? as f32;
        }
        Some((f64::from(used) * 256.0).round() as i32)
    }

    /// As the code that `wayland-scanner` generates for `set_scale` does it.
    fn sent(scale: f64) -> i32 {
        (scale * 256.0) as i32
    }

    #[test]
    fn hyprland_keeps_every_scale_that_is_chosen() {
        for size in MODES {
            for hundredths in 11..=1000 {
                let asked = f64::from(hundredths) / 100.0;
                let Some(used) = nearest_valid(asked, &mode(size)) else {
                    continue;
                };
                let shown = hyprland(sent(used), size).map(|s| f64::from(s) / 256.0);
                // Hyprland rounds what it reports.
                let same = shown == Some((used * 256.0).round() / 256.0);
                assert!(
                    same,
                    "{size:?}: asked {asked}, sent {used}, shown {shown:?}"
                );
                assert_eq!(nearest_valid(used, &mode(size)), Some(used), "{size:?}");
            }
        }
    }

    #[test]
    fn every_scale_hyprland_shows_is_saved_and_kept() {
        for size in MODES {
            for wire in 26..=2560 {
                let Some(live) = hyprland(wire, size) else {
                    continue;
                };
                let live = f64::from(live) / 256.0;
                // Set by hand to 0.1 or above 10, which no config can name.
                if live == 26.0 / 256.0 || !in_range(live) {
                    continue;
                }
                let saved: f64 = saved_text(live, &mode(size)).parse().unwrap();
                let used = nearest_valid(saved, &mode(size));
                let kept = used.is_some_and(|u| {
                    (u - live).abs() <= TOLERANCE && (u - saved).abs() <= TOLERANCE
                });
                assert!(kept, "{size:?}: live {live}, saved {saved}, used {used:?}");
            }
        }
    }

    #[test]
    fn the_search_goes_up_first() {
        for (asked, size, used) in [
            (1.3, (1920, 1080), Some(160.0 / 120.0)),
            // 1.5 is equally far.
            (1.55, (1920, 1080), Some(1.6)),
            (1.7, (1920, 1080), Some(200.0 / 120.0)),
            // 1.0 is equally far.
            (1.5, (1366, 768), Some(2.0)),
            (5.0, (1366, 768), None),
        ] {
            assert_eq!(nearest_valid(asked, &mode(size)), used, "{asked} {size:?}");
        }
    }

    #[test]
    fn a_scale_that_fits_only_as_a_whole_number_is_not_chosen() {
        // 900 / (125 / 120) is 864, but 863.9999999999999 for Hyprland.
        assert_eq!(nearest_valid(125.0 / 120.0, &mode((1600, 900))), Some(1.0));
    }

    #[test]
    fn the_result_can_always_be_sent() {
        for size in MODES {
            for asked in [0.1000001, 0.101, 0.105, 0.11, 0.12, 9.99, 10.0] {
                let used = nearest_valid(asked, &mode(size)).unwrap_or(asked);
                assert!((26..=2560).contains(&sent(used)), "{size:?} {asked} {used}");
            }
        }
    }

    #[test]
    fn a_sent_scale_that_fits_too_is_the_one_chosen() {
        assert_eq!(nearest_valid(0.16, &mode((1680, 1050))), Some(42.0 / 256.0));
    }

    #[test]
    fn a_scale_the_protocol_cannot_carry_is_not_used_as_it_is() {
        // 2020x1010 divides by 1.01, but 258/256 is what would be sent.
        assert_eq!(nearest_valid(1.01, &mode((2020, 1010))), Some(1.0));
    }

    #[test]
    fn every_wire_scale_reads_back_as_the_same_step() {
        for step in 1..=2560 {
            let live = f64::from(step) / 256.0;
            let read: f64 = scale_text(live).parse().unwrap();
            assert_eq!((read * 256.0).round() as i32, step, "{live} → {read}");
        }
    }
}
