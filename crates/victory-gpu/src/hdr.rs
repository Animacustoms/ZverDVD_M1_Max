//! mac (`VICTORY_HDR=1`, off by default): HDR10 output. Not whole yet: this
//! is its first part, and with it alone the title is still told "off".
//!
//! From Florida Driving Sim ab50149 (`crates/fds-gpu/src/hdr.rs`,
//! GPL-3.0-or-later; there `FDS_HDR`): the three numbers the title is given,
//! the override of the peak, and the scene's plane told by its colour space.
//!
//! How it is to go, as there: with the switch, and a display that has room
//! above SDR white, the title's question (`XDisplayTryEnableHdrMode`) is
//! answered "on" with the display's luminance (least, most, most over the
//! whole screen, in nits). The title then presents its scene as a plane of
//! its own in HDR10 (BT.2020, PQ: colour space 12) and its interface as a
//! second plane in sRGB, where with HDR off it presents one SDR picture; its
//! own tone curve to SDR is not run. The present puts both on one layer in
//! PQ, the SDR parts converted with white at `VICTORY_HDR_PAPER_WHITE` nits.
//!
//! Ours: HDR is not turned on while frame generation is (`VICTORY_FRAMEGEN`):
//! that mixes finished frames and has no PQ way yet; a line says so, and the
//! title is told "off". And until the present can show HDR (the layer in PQ
//! and the PQ ways of its pipelines: `PRESENT_READY`) the answer is "off"
//! with the switch too; the line then gives what the display has, which the
//! bridge is asked for already.

/// The switch.
pub const SWITCH: &str = "VICTORY_HDR";

/// `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`, the colour space of an HDR10 plane.
const HDR10: u32 = 12;

/// What the bridge says of the display: the most it can show, in nits, and
/// the nits SDR white is shown at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub max_nits: f32,
    pub paper_white: f32,
}

/// The display, if it has room above SDR white: asked of the bridge
/// (`hdr_display`: the screens' room, once, on the main thread).
fn display() -> Option<Display> {
    #[cfg(windows)]
    {
        let asked = crate::metal::metal()?.hdr_display();
        (asked.on != 0).then_some(Display { max_nits: asked.max_nits, paper_white: asked.paper_white })
    }
    #[cfg(not(windows))]
    None
}

/// Whether the present can show HDR: the layer in PQ and the PQ ways of its
/// pipelines. Not yet: until it can, HDR is refused whatever the display.
const PRESENT_READY: bool = false;

/// Why HDR is not turned on though the switch asks for it; `None`: it is.
fn refused(frame_generation: bool, display: Option<Display>, present_ready: bool) -> Option<&'static str> {
    if frame_generation {
        Some("frame generation is on (VICTORY_FRAMEGEN), which has no HDR way yet")
    } else if display.is_none() {
        Some("no display with room above SDR white is known")
    } else if !present_ready {
        Some("the display has room, but the present cannot show HDR yet (the layer and its pipelines are still SDR)")
    } else {
        None
    }
}

/// The luminance the title maps its picture to, in nits: least, most, and
/// most over the whole screen. `None`: SDR, and the title is told "off".
/// Worked out once, so the title's answer and the layer always agree.
/// `VICTORY_HDR_MAX_NITS` (200 to 10,000) is the peak in place of the
/// display's.
pub fn display_info() -> Option<[f32; 3]> {
    static INFO: std::sync::OnceLock<Option<[f32; 3]>> = std::sync::OnceLock::new();
    *INFO.get_or_init(|| {
        if !crate::switch::on(SWITCH) {
            return None;
        }
        let frame_generation = std::env::var("VICTORY_FRAMEGEN").is_ok_and(|v| !matches!(v.trim(), "" | "0"));
        let screen = display();
        if let Some(why) = refused(frame_generation, screen, PRESENT_READY) {
            tracing::warn!(
                display = ?screen,
                "{SWITCH}=1: HDR is not turned on: {why}; the title is told \"off\" and presents SDR as without the switch"
            );
            return None;
        }
        let screen = screen?;
        let asked = std::env::var("VICTORY_HDR_MAX_NITS").ok();
        let info = luminance(screen.max_nits, asked.as_deref());
        tracing::info!(
            min_nits = info[0],
            max_nits = info[1],
            paper_white = screen.paper_white,
            "{SWITCH}=1: HDR is on: the title is told the display's luminance and presents its scene in HDR10"
        );
        Some(info)
    })
}

/// The 16 bytes at `at` in the title's memory, read so that a page that is
/// not there gives `None`: what the title's struct for the luminance holds
/// before the three floats are written into it (a review's precaution: the
/// struct is three floats by the console's header, not checked against the
/// title's image; what lies after the twelfth byte is said in the log).
pub fn peek(at: usize) -> Option<[u8; 16]> {
    #[cfg(windows)]
    {
        let mut bytes = [0u8; 16];
        crate::host::read_into(at as *const u8, &mut bytes).then_some(bytes)
    }
    #[cfg(not(windows))]
    {
        let _ = at;
        None
    }
}

/// macOS gives no separate limit for the whole screen: the title gets the
/// peak for both.
fn luminance(display: f32, asked: Option<&str>) -> [f32; 3] {
    let max = asked.and_then(|v| v.trim().parse::<f32>().ok()).filter(|n| n.is_finite()).map_or(display, |n| n.clamp(200.0, 10_000.0));
    [0.001, max, max]
}

/// Which of the presented planes carries the HDR10 scene, by their colour
/// spaces. With HDR on the title may hand its interface's plane first, so
/// the order alone does not say.
pub fn scene_plane(colour_spaces: &[u32]) -> Option<usize> {
    colour_spaces.iter().position(|&c| c == HDR10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scene_is_the_hdr10_plane_wherever_it_is() {
        assert_eq!(scene_plane(&[0, HDR10]), Some(1));
        assert_eq!(scene_plane(&[HDR10, 0]), Some(0));
        assert_eq!(scene_plane(&[0, 0]), None);
        assert_eq!(scene_plane(&[]), None);
    }

    #[test]
    fn the_asked_luminance_is_held_to_what_hdr10_has() {
        assert_eq!(luminance(1015.0, None), [0.001, 1015.0, 1015.0]);
        assert_eq!(luminance(1015.0, Some("600"))[1], 600.0);
        assert_eq!(luminance(1015.0, Some("5"))[1], 200.0);
        assert_eq!(luminance(1015.0, Some("99999"))[1], 10_000.0);
        assert_eq!(luminance(1015.0, Some("bright"))[1], 1015.0);
        assert_eq!(luminance(1015.0, Some("NaN"))[1], 1015.0);
    }

    /// HDR is not turned on with frame generation, nor without a display
    /// that has room; with both in order it is.
    #[test]
    fn hdr_is_refused_with_frame_generation_or_without_a_display() {
        let display = Some(Display { max_nits: 1_000., paper_white: 203. });
        assert!(refused(true, display, true).unwrap().contains("frame generation"));
        assert!(refused(false, None, true).unwrap().contains("no display"));
        assert!(refused(false, display, false).unwrap().contains("cannot show HDR yet"));
        assert_eq!(refused(false, display, true), None);
        // (The present is not ready in this tree: nothing turns HDR on.)
        assert!(!PRESENT_READY);
        // (The switch is not set in the tests: off.)
        assert_eq!(display_info(), None);
    }
}
