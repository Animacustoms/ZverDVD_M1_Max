//! mac (`VICTORY_HDR=1`, off by default): HDR10 output. Not seen in the title
//! yet: its passes are checked by a test on the GPU, its look by nobody.
//!
//! From Florida Driving Sim ab50149 (`crates/fds-gpu/src/hdr.rs`,
//! GPL-3.0-or-later; there `FDS_HDR`): the three numbers the title is given,
//! the override of the peak, and the scene's plane told by its colour space.
//!
//! How it goes, as there: with the switch, and an HDR display, the title's
//! question (`XDisplayTryEnableHdrMode`) is answered "on" with the display's luminance (least, most, most over the
//! whole screen, in nits). The title then presents its scene as a plane of
//! its own in HDR10 (BT.2020, PQ: colour space 12) and its interface as a
//! second plane in sRGB, where with HDR off it presents one SDR picture; its
//! own tone curve to SDR is not run. The present puts both on one layer in
//! PQ, the SDR parts converted with white at `VICTORY_HDR_PAPER_WHITE` nits.
//!
//! Ours: of the ways of frame generation (`VICTORY_FRAMEGEN`) `mvfg` alone
//! takes a scene in PQ; with another HDR is not turned on. Nor on a screen
//! that is no HDR one, by the bridge's rule (`hdr_told`: 2.5 times SDR white and
//! more, on the screen the window opens on). A line says why, the title is
//! told "off", and everything is as without the switch.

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

/// The display, if it is an HDR one: asked of the bridge (`hdr_display`: the
/// screens' room, once, on the main thread).
fn display() -> Option<Display> {
    #[cfg(windows)]
    {
        // The title asks before it makes its window, and Wine loads its Mac
        // driver, whose main thread the screens are asked on, for a process's
        // first call about windows: this is one.
        // SAFETY: a plain question.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN) };
        let asked = crate::metal::metal()?.hdr_display();
        (asked.on != 0).then_some(Display { max_nits: asked.max_nits, paper_white: asked.paper_white })
    }
    #[cfg(not(windows))]
    None
}

/// Why HDR is not turned on though the switch asks for it; `None`: it is.
/// `frame_generation` is `VICTORY_FRAMEGEN` as it is set, empty without it.
fn refused(frame_generation: &str, display: Option<Display>) -> Option<&'static str> {
    let generation = match frame_generation.trim() {
        "" | "0" | "mvfg" => None,
        "metalfx" => Some("frame generation by MetalFX (VICTORY_FRAMEGEN=metalfx) was not tried with a scene in PQ; VICTORY_FRAMEGEN=mvfg takes one"),
        _ => Some("frame generation by mixing two frames (VICTORY_FRAMEGEN) has no way for a scene in PQ; VICTORY_FRAMEGEN=mvfg has one"),
    };
    if generation.is_some() {
        generation
    } else if display.is_none() {
        Some("the title's screen is not an HDR one, or there is no Metal bridge to ask it through (its lines \"HDR:\" say what was found)")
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
        let frame_generation = std::env::var("VICTORY_FRAMEGEN").unwrap_or_default();
        let screen = display();
        if let Some(why) = refused(&frame_generation, screen) {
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
            whole_screen_nits = info[2],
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
/// peak, held to the 1,000 nits an XDR panel keeps up over all of it (from
/// BareMetalVI #965, AnastasisKon, 83ae7a08, GPL-3.0).
fn luminance(display: f32, asked: Option<&str>) -> [f32; 3] {
    let max = asked.and_then(|v| v.trim().parse::<f32>().ok()).filter(|n| n.is_finite()).map_or(display, |n| n.clamp(200.0, 10_000.0));
    [0.001, max, max.min(1_000.0)]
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
        assert_eq!(luminance(1600.0, None), [0.001, 1600.0, 1000.0]);
        assert_eq!(luminance(500.0, None), [0.001, 500.0, 500.0]);
        assert_eq!(luminance(500.0, Some("1200")), [0.001, 1200.0, 1000.0]);
        assert_eq!(luminance(1015.0, Some("600"))[1], 600.0);
        assert_eq!(luminance(1015.0, Some("5"))[1], 200.0);
        assert_eq!(luminance(1015.0, Some("99999"))[1], 10_000.0);
        assert_eq!(luminance(1015.0, Some("bright"))[1], 1015.0);
        assert_eq!(luminance(1015.0, Some("NaN"))[1], 1015.0);
    }

    /// HDR is not turned on with a frame generation that has no way for PQ,
    /// nor without a display that has room; with both in order it is, with
    /// `mvfg` too.
    #[test]
    fn hdr_is_refused_with_other_frame_generation_than_mvfg_or_without_a_display() {
        let display = Some(Display { max_nits: 1_000., paper_white: 203. });
        assert!(refused("metalfx", display).unwrap().contains("MetalFX"));
        assert!(refused("1", display).unwrap().contains("mixing"));
        for generation in ["", "0", "mvfg"] {
            assert_eq!(refused(generation, display), None, "{generation}");
            assert!(refused(generation, None).unwrap().contains("not an HDR one"), "{generation}");
        }
        // Without the switch it is off, whatever the display.
        if std::env::var_os(SWITCH).is_none() {
            assert_eq!(display_info(), None);
        }
    }
}
