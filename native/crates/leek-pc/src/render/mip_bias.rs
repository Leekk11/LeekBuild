//! What is added to the level at which surfaces are read (`LARP_MIP_BIAS`): the scene has fewer pixels than the screen under an upscaler, and textures
//! would be read a level too coarse for it. From Tequila's `mip_bias.rs` and `sampler.rs`, in part after larp-more-better v0.7.0 (GPL-3.0-or-later).
//!
//! A negative secondary bias marks samplers the title already compensates for its own upscaler.
//! Stable DLSS replaces that compensation with the same bounded bias used on unmarked surfaces.
use std::sync::OnceLock;

use larp_game::settings::{MIP_AUTO, MIP_AUTO_SOFT, MIP_STABLE};

/// `LARP_TEXTURE_BIAS=nvidia`: the marked ones go by the numbers of NVIDIA's guide.
fn nvidia() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_TEXTURE_BIAS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("nvidia")))
}

/// Include the upscaler in the live sampler state even when switching at the same resolution.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Bias {
    pub wanted: f32,
    pub part: Option<f32>,
    pub dlss: bool,
}

/// The adjustment to the sampler's primary bias, including its secondary bias.
pub(super) fn added(Bias { wanted, part, dlss }: Bias, own: f32, second: f32) -> f32 {
    if wanted == 0.0 {
        return 0.0;
    }
    let second = if second.is_finite() { second.clamp(-2.0, 31.0 / 16.0) } else { 0.0 };
    let part = part.filter(|p| p.is_finite() && *p > 0.0);
    if dlss && f64::from(wanted) == MIP_STABLE && let Some(scale) = part && !(second < 0.0 && nvidia()) {
        // The title's negative mark includes an extra level. Use the actual drawn fraction
        // once, never sharpen an already sharp sampler, and leave DLAA at native detail.
        let offset = if own < 0.0 { 0.0 } else { scale.log2().clamp(-1.0, 0.0) };
        return second.max(0.0) + offset;
    }
    let level = |own: f32| match f64::from(wanted) {
        // (NVIDIA's guide for DLSS wants one level more on top.)
        MIP_AUTO => part.map_or(0.0, |p| p.log2() - 1.0),
        MIP_AUTO_SOFT => part.map_or(0.0, f32::log2),
        // (Only where the engine has not asked for finer ones already.)
        MIP_STABLE => part.filter(|&p| p < 1.0 && own >= 0.0).map_or(0.0, f32::log2),
        larp_game::settings::MIP_ZERO => 0.0,
        _ => wanted,
    };
    let mode = [MIP_AUTO, MIP_AUTO_SOFT, MIP_STABLE].contains(&f64::from(wanted));
    match (second < 0.0, mode) {
        (true, true) => softer(second, part, nvidia()),
        (true, false) => softer(second, part, nvidia()) + level(own),
        (false, true) => second + level(own + second),
        (false, false) => second + level(own),
    }
}

/// The engine's mark, which is log2 of the part less one, at least -2.
fn softer(second: f32, part: Option<f32>, nvidia: bool) -> f32 {
    let part = part.filter(|&p| p > 0.2);
    let by = if nvidia {
        // The guide's within 0.05, less and less of it towards the full size.
        let part = part.unwrap_or_else(|| 2f32.powf((second + 1.0).min(0.0)));
        if part >= 0.99 {
            1.0
        } else {
            let coarser = part.log2();
            let wants = coarser - ((0.99 - part) / (0.99 - 0.85)).clamp(0.0, 1.0) * 0.95;
            (wants - (coarser - 1.0).clamp(-2.0, 0.0)).clamp(-1.0, 1.0)
        }
    } else {
        let coarser = part.filter(|&p| p <= 1.0).map_or((-(second + 1.0)).max(0.0), |p| -p.log2());
        let by = if coarser <= 1.0 { coarser } else { 1.0 + (coarser - 1.0) * (0.25 / 0.585) };
        ((by * 100.0).round() / 100.0).max(0.58)
    };
    (second + by).clamp(-3.0, 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STABLE: f32 = MIP_STABLE as f32;

    fn added(wanted: f32, part: Option<f32>, own: f32, second: f32) -> f32 {
        super::added(Bias { wanted, part, dlss: false }, own, second)
    }

    #[test]
    fn stable_dlss_uses_at_most_one_mip_even_on_marked_textures() {
        for (height, expected) in [(1080, 0.0), (720, -0.585), (624, -0.791), (540, -1.0), (360, -1.0)] {
            let part = height as f32 / 1080.0;
            let bias = Bias { wanted: STABLE, part: Some(part), dlss: true };
            assert!((super::added(bias, 0.0, 0.0) - expected).abs() < 0.001);
            if !nvidia() {
                let mark = part.log2() - 1.0;
                assert!((super::added(bias, 0.0, mark) - expected).abs() < 0.001);
                assert_eq!(super::added(bias, -0.5, mark), 0.0);
            }
            for (wanted, offset) in [(larp_game::settings::MIP_ZERO as f32, 0.0), (-0.125, -0.125), (0.5, 0.5)] {
                assert_eq!(super::added(Bias { wanted, ..bias }, 0.0, 0.0), offset);
            }
        }
    }

    #[test]
    fn zero_offset_keeps_the_secondary_bias_and_off_skips_it() {
        assert_eq!(added(larp_game::settings::MIP_ZERO as f32, None, 0.0, 0.5), 0.5);
        assert_eq!(added(0.0, None, 0.0, 0.5), 0.0);
    }

    #[test]
    fn a_mode_follows_what_is_drawn_and_never_asks_twice() {
        let [auto, soft] = [MIP_AUTO as f32, MIP_AUTO_SOFT as f32];
        let near = |a: f32, b: f32| assert!((a - b).abs() < 1e-3, "{a} {b}");
        near(added(auto, Some(2.0 / 3.0), 0.0, 0.0), -1.585);
        near(added(soft, Some(0.5), -1.0, 0.0), -1.0);
        near(added(STABLE, Some(2.0 / 3.0), 0.0, 0.0), -0.585);
        near(added(STABLE, Some(0.5), 0.25, 0.0), -1.0);
        for (part, own) in [(Some(0.5), -0.25), (Some(1.0), 0.0), (Some(1.5), 0.0), (None, 0.0)] {
            assert_eq!(added(STABLE, part, own, 0.0), 0.0);
        }
        assert_eq!([added(auto, None, 0.0, 0.0), added(-1.5, None, 0.0, 0.0), added(0.5, Some(0.5), 0.0, 0.0), added(0.0, Some(0.5), 0.0, -2.0)], [0.0, -1.5, 0.5, 0.0]);
        assert_eq!(added(STABLE, None, 0.25, 0.5), 0.5);
    }

    /// The numbers of Tequila's own test.
    #[test]
    fn what_the_engine_marked_is_made_softer() {
        for (part, second, plain, guide) in
            [(1.0, -1.0, -0.42, 0.0), (2.0 / 3.0, -1.585, -1.005, -1.535), (0.5, -2.0, -1.0, -1.95), (1.0 / 3.0, -2.0, -0.75, -2.534_962_4), (0.5, -0.5, 0.0, -0.45)]
        {
            let is = [false, true].map(|nvidia| softer(second, Some(part), nvidia));
            assert!((is[0] - plain).abs() < 1e-3 && (is[1] - guide).abs() < 1e-3, "{part} {second}: {is:?}");
        }
        if !nvidia() {
            assert!((added(STABLE, Some(0.5), 0.0, -2.0) + 1.0).abs() < 1e-5 && (added(0.5, Some(0.5), 0.0, -2.0) + 0.5).abs() < 1e-5);
        }
    }
}
