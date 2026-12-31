//! Texture upgrades at driving speed. Adapted from recompdev/tequila Native
//! (6c821b9a6, engine/at_speed.rs), LarpSandwich Native by MochaMishu and
//! VK v0.9.2, GPL-3.0-or-later.
//!
//! Streaming grades run from 0 (coarsest) to 3. The title's upgrade limiter can
//! return 0 even for a 2 -> 3 request. Keep existing detail when upgrades are
//! constrained, while still allowing real eviction requests through unchanged.
use std::sync::OnceLock;

const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const IMAGE_SIZE: usize = 0xB06_D000;

// cmp cl, dl; ja +3; mov eax, ecx; ret; cmp byte ptr [driving], 1
const MAY: usize = 0x4FC_AB50;
const ENTRY: [u8; 14] = [
    0x38, 0xD1, 0x77, 0x03, 0x89, 0xC8, 0xC3, 0x80, 0x3D, 0xBF, 0xCC, 0x90, 0x04, 0x01,
];
// Match the complete leaf through its final jump, including every RIP-relative load.
pub(crate) const CHECK: std::ops::Range<usize> = MAY..0x4FC_ABAB;
const HASH: &str = "0c6ef1ff7a52f841dbbe180c377d8f7e41b0f7b82e6a4854971219ee20f29ed0";
const LARGE_RVA: usize = 0x615_9CA0;
// The engine snapshots this state for all streaming workers once a frame.
const SPEED: usize = 0x98D_7810;
const DRIVING: usize = 0x98D_781D;
const MARK: usize = 0x98D_7820;
const LIMIT: usize = 0x98D_7830;
const RADIUS: usize = 0xC8;
const LARGE: f32 = 7.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Game,
    Soft,
    Fine,
}
use Mode::{Fine, Game, Soft};

static HOOK: OnceLock<(usize, Mode)> = OnceLock::new();

fn configured(value: Option<&str>) -> Option<Mode> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "off" | "0" | "false" | "no") => None,
        Some("game") => Some(Game),
        Some("soft" | "1" | "on") => Some(Soft),
        Some("fine" | "2") => Some(Fine),
        Some(word) => {
            tracing::warn!("LARP_TEXTURES_AT_SPEED={word:?} ignored, keeping title default");
            None
        }
    }
}

/// Start at the title's limit so no object loses detail earlier. Spread the
/// transition over the next 20%, with a stable threshold for each object.
fn on_ramp(thing: usize, speed: f32, limit: f32) -> bool {
    let place = if thing == 0 {
        0.5
    } else {
        ((thing as u64 >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as f32 / (1u64 << 24) as f32
    };
    speed >= limit * (1.0 + 0.2 * place)
}

fn upgrade(mode: Mode, wanted: u8, now: u8, large: bool, marked: bool, tight: bool) -> u8 {
    let game = if !large {
        0
    } else if marked {
        1
    } else {
        wanted.min(2)
    };
    match mode {
        Game => game,
        _ if tight => game.max(now),
        Soft if !large => wanted.min(2),
        _ => wanted,
    }
}

/// # Safety
/// `state` points to the title's driving snapshot at SPEED. A non-null `thing` has
/// a readable radius at RADIUS throughout this call.
unsafe fn grade(
    state: usize,
    mode: Mode,
    wanted: u8,
    now: u8,
    thing: usize,
    tight: impl FnOnce() -> bool,
) -> u8 {
    if wanted <= now {
        return wanted;
    }
    // SAFETY: the title provides its frame snapshot and either a live object or null.
    // Leave the shared limit alone, as it also decides which reads are urgent.
    unsafe {
        if ((state + (DRIVING - SPEED)) as *const u8).read_volatile() != 1 {
            return wanted;
        }
        let speed = (state as *const f32).read_volatile();
        let limit = ((state + (LIMIT - SPEED)) as *const f32).read_volatile();
        // The title's vucomiss / jb also skips the object read for unordered operands.
        if speed < limit || speed.is_nan() || limit.is_nan() {
            return wanted;
        }
        let tight = mode != Game && tight();
        if !tight && (mode == Fine || (mode == Soft && !on_ramp(thing, speed, limit))) {
            return wanted;
        }
        let radius = if thing == 0 {
            0.0
        } else {
            ((thing + RADIUS) as *const f32).read_unaligned()
        };
        let marked = ((state + (MARK - SPEED)) as *const u8).read_volatile() != 0;
        upgrade(
            mode,
            wanted,
            now,
            radius >= LARGE || radius.is_nan(),
            marked,
            tight,
        )
    }
}

extern "system" fn becomes(wanted: u8, now: u8, thing: usize) -> u32 {
    let Some(&(state, mode)) = HOOK.get() else {
        return wanted.into();
    };
    // SAFETY: the original call supplies the object. The installed state is the
    // same frame snapshot as the title reads. Pressure only reads cached atomics.
    unsafe {
        grade(
            state,
            mode,
            wanted,
            now,
            thing,
            larp_gpu::frame::mip_limits::live_memory_pressure,
        )
    }
    .into()
}

fn verified(hash: &str, base: usize, len: usize) -> bool {
    hash == RETAIL
        && len == IMAGE_SIZE
        && base != 0
        && base.is_multiple_of(4)
        && base.checked_add(len).is_some()
}

fn matches(code: &[u8], threshold: &[u8]) -> bool {
    code.starts_with(&ENTRY)
        && threshold == LARGE.to_le_bytes()
        && blake3::hash(code).to_hex().as_str() == HASH
}

/// # Safety
/// The mapped image corresponds to the supplied original hash. Install once,
/// with the image idle and before any streaming workers have started.
pub(crate) unsafe fn install(hash: &str, base: usize, len: usize) {
    let Some(mode) = configured(std::env::var("LARP_TEXTURES_AT_SPEED").ok().as_deref()) else {
        return;
    };
    if !verified(hash, base, len) {
        tracing::warn!("textures at speed: unverified image, keeping original limiter");
        return;
    }
    // SAFETY: .text and .rdata ranges in the checked retail image. Do not
    // retain a reference to these bytes over the replacement.
    let valid = unsafe {
        matches(
            std::slice::from_raw_parts((base + MAY) as *const u8, CHECK.len()),
            std::slice::from_raw_parts((base + LARGE_RVA) as *const u8, 4),
        )
    };
    if !valid || HOOK.set((base + SPEED, mode)).is_err() {
        tracing::warn!("textures at speed: unexpected code or duplicate hook, skipping");
        return;
    }
    // SAFETY: full leaf replacement, same Win64 arguments and return. The
    // loader checks the displaced instructions again immediately before writing.
    match unsafe { larp_loader::replace(base + MAY, &ENTRY, becomes as *const () as usize) } {
        Ok(()) => tracing::info!(?mode, "textures at speed: installed"),
        Err(why) => tracing::warn!("textures at speed: keeping original limiter: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driving_overrides_leave_a_separate_rollback() {
        assert_eq!(configured(None), None);
        for off in ["", " OFF ", "0", "false", "no", "?"] {
            assert_eq!(configured(Some(off)), None);
        }
        for (text, mode) in [
            ("game", Game),
            ("soft", Soft),
            ("1", Soft),
            ("on", Soft),
            ("2", Fine),
            (" FINE ", Fine),
        ] {
            assert_eq!(configured(Some(text)), Some(mode));
        }
    }

    #[test]
    fn even_under_pressure_an_upgrade_never_discards_a_resident_level() {
        for (large, mark, original, soft) in [
            (false, false, 0, 2),
            (false, true, 0, 2),
            (true, false, 2, 3),
            (true, true, 1, 3),
        ] {
            assert_eq!(upgrade(Game, 3, 2, large, mark, false), original);
            assert_eq!(upgrade(Soft, 3, 0, large, mark, false), soft);
            assert_eq!(upgrade(Fine, 3, 0, large, mark, false), 3);
            for mode in [Soft, Fine] {
                for wanted in 1..=3 {
                    for now in 0..wanted {
                        let held = upgrade(mode, wanted, now, large, mark, true);
                        assert_eq!(held, original.min(wanted).max(now));
                        assert!(
                            (now..=wanted)
                                .contains(&upgrade(mode, wanted, now, large, mark, false))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn driving_snapshot_respects_speed_radius_and_real_downgrades() {
        #[repr(align(4))]
        struct State([u8; LIMIT - SPEED + 4]);
        let check =
            |driving, speed: f32, limit: f32, radius: Option<f32>, mode, wanted, now, tight| {
                let mut state = State([0; LIMIT - SPEED + 4]);
                state.0[..4].copy_from_slice(&speed.to_le_bytes());
                state.0[DRIVING - SPEED] = driving;
                state.0[LIMIT - SPEED..].copy_from_slice(&limit.to_le_bytes());
                let mut thing = [0u8; RADIUS + 4];
                let at = radius.map_or(0, |r| {
                    thing[RADIUS..].copy_from_slice(&r.to_le_bytes());
                    thing.as_ptr().addr()
                });
                // SAFETY: both the aligned snapshot and the optional object are local to this call.
                unsafe { grade(state.0.as_ptr().addr(), mode, wanted, now, at, || tight) }
            };
        for (driving, speed, limit) in [
            (0, 40.0, 28.0),
            (2, 40.0, 28.0),
            (1, 27.9, 28.0),
            (1, f32::NAN, 28.0),
            (1, 30.0, f32::NAN),
        ] {
            assert_eq!(check(driving, speed, limit, None, Soft, 3, 1, true), 3);
            assert_eq!(check(driving, speed, limit, None, Soft, 3, 1, false), 3);
        }
        for (radius, large) in [
            (None, false),
            (Some(6.999), false),
            (Some(7.0), true),
            (Some(f32::NAN), true),
        ] {
            assert_eq!(
                check(1, 28.0, 28.0, radius, Game, 3, 2, false),
                if large { 2 } else { 0 }
            );
            assert_eq!(
                check(1, 40.0, 28.0, radius, Soft, 3, 1, false),
                if large { 3 } else { 2 }
            );
            assert_eq!(check(1, 40.0, 28.0, radius, Fine, 3, 2, false), 3);
            assert_eq!(check(1, 28.0, 28.0, radius, Soft, 3, 2, true), 2);
            assert_eq!(check(1, 40.0, 28.0, radius, Fine, 1, 3, true), 1);
            assert_eq!(check(1, 40.0, 28.0, radius, Soft, 3, 3, false), 3);
        }
    }

    #[test]
    fn the_ramp_is_stable_per_object_and_tracks_the_engine_limit() {
        let things = (0..4096).map(|n| 0x2_4000_0000 + n * 0x1a0);
        for (speed, expected) in [
            (27.9, 0.0),
            (29.4, 0.25),
            (30.8, 0.5),
            (32.2, 0.75),
            (34.0, 1.0),
        ] {
            let n = things.clone().filter(|&t| on_ramp(t, speed, 28.0)).count();
            assert!((n as f32 / 4096.0 - expected).abs() < 0.02);
            assert!(
                things
                    .clone()
                    .all(|t| on_ramp(t, speed, 28.0) == on_ramp(t, speed * 2.0, 56.0))
            );
        }
    }

    #[test]
    fn unverified_or_incomplete_image_is_rejected_before_reading() {
        assert!(verified(RETAIL, 0x10000, IMAGE_SIZE));
        assert!(!verified(RETAIL, 0, IMAGE_SIZE));
        assert!(!verified(RETAIL, usize::MAX - 3, IMAGE_SIZE));
        assert!(!verified(RETAIL, 0x10001, IMAGE_SIZE));
        assert!(!verified(RETAIL, 0x10000, IMAGE_SIZE - 1));
        assert!(!verified(&RETAIL[..16], 0x10000, IMAGE_SIZE));
    }

    #[test]
    #[ignore = "optional local retail PE, read as data only"]
    fn retail_fixture_matches_limiter_and_snapshot() {
        use iced_x86::{Decoder, DecoderOptions};
        let file = std::fs::read(std::env::var_os("GAMEFILE").unwrap()).unwrap();
        let pe = larp_pe::ImageInfo::parse(&file).unwrap();
        assert!(verified(
            blake3::hash(&file).to_hex().as_str(),
            0x10000,
            pe.size_of_image as usize
        ));
        let offset = |rva| pe.rva_to_file_offset(rva as u32).unwrap() as usize;
        let mut body = file[offset(MAY)..offset(CHECK.end)].to_vec();
        let threshold = &file[offset(LARGE_RVA)..][..4];
        assert!(matches(&body, threshold));
        assert!(!matches(&body, &6.0f32.to_le_bytes()));
        assert_eq!(&body[..14], ENTRY);
        let mut globals = vec![];
        let mut boundary = false;
        for ins in Decoder::with_ip(64, &body, MAY as u64, DecoderOptions::NONE) {
            assert!(!ins.is_invalid());
            boundary |= ins.next_ip() as usize == MAY + ENTRY.len();
            if ins.is_ip_rel_memory_operand() {
                globals.push(ins.ip_rel_memory_address() as usize);
            }
        }
        assert!(boundary);
        assert_eq!(globals, [DRIVING, SPEED, LIMIT, LARGE_RVA, MARK]);
        let data = pe.sections.iter().find(|s| s.name == ".data").unwrap();
        assert!(SPEED >= data.rva as usize && LIMIT + 4 <= (data.rva + data.virtual_size) as usize);
        for i in 0..body.len() {
            body[i] ^= 1;
            assert!(!matches(&body, threshold), "corrupt byte +{i:x}");
            body[i] ^= 1;
        }
    }
}
