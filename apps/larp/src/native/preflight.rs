//! Whether a card of this PC can draw what the native program asks of it, before anything is made for it: the same questions as the program's own
//! (`native/`'s `render/card.rs`), asked in a process of its own (`leek_build native-card`), so that the classic start has no device of ours in it and a
//! driver that fails here ends nobody else. From Darner's `native/card.rs` (GPL-3.0-or-later).

use super::card::{self, NVIDIA};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const CAN: &str = "card: ";
const CANNOT: &str = "no card: ";
const PATIENCE: Duration = Duration::from_secs(30);

/// The card the native program would take, with its driver's version. `Err`: there is none, and what each lacks.
pub(super) fn ask(options: card::Options, stop: &super::Stop) -> Result<Selected> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut other = Command::new(std::env::current_exe()?);
    other.arg("native-card").env("LARP_CVV", if options.cvv || card::driver_allowed(std::env::var("LARP_CVV").ok().as_deref()) { "1" } else { "0" }).env_remove("LARP_LOG_FILE").env_remove(card::ADAPTER_LUID)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
    if let Some(n) = options.adapter {
        other.env("LARP_ADAPTER", format!("#{n}"));
    } else {
        other.env_remove("LARP_ADAPTER");
    }
    let mut other = other.spawn().context("asking the graphics card")?;
    let began = Instant::now();
    let ended = loop {
        if let Some(ended) = other.try_wait()? {
            break ended;
        }
        if began.elapsed() > PATIENCE || stop.requested() {
            let _ = other.kill();
            let _ = other.wait();
            stop.check()?;
            bail!("the graphics card did not say what it can do within {} s", PATIENCE.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    other.stdout.take().context("what the card said")?.read_to_string(&mut said)?;
    read(&said).unwrap_or_else(|| bail!("the graphics card could not be asked ({ended})"))
}

/// What the answer ends with: the kind of card its programs are made for (`larp_pack::Card`, in one word).
const KIND: &str = ", programs for ";

/// The kind of card in what [`ask`] says.
pub(super) fn kind(card: &str) -> &str {
    card.rsplit_once(KIND).map_or("", |c| c.1)
}

fn is_blackwell_adapter(nvidia: bool, name: &str) -> bool {
    if !nvidia {
        return false;
    }
    let name = name.to_ascii_uppercase();
    let mut words = name.split_ascii_whitespace();
    words.clone().any(|word| word == "BLACKWELL")
        || (!words.clone().any(|word| matches!(word, "ADA" | "QUADRO"))
            && words.any(|word| word == "RTX")
            && words.next().is_some_and(|model| {
                let digits = model.strip_suffix("TI").or_else(|| model.strip_suffix('D')).unwrap_or(model);
                matches!(digits.as_bytes(), [b'5', b'0', b'1'..=b'9', b'0'..=b'9'])
            }))
}

/// The kind of a card, as `larp_pack::Card` reads and writes it: its maker, the most lanes of a wave it runs, and what else the translator asks of a
/// card (`larp-gpu`'s `host.rs` tells it the same for the classic renderer).
fn kind_of(said: &DXGI_ADAPTER_DESC1, name: &str, device: &ID3D12Device, can: &card::Can) -> String {
    let mut waves = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
    // SAFETY: a structure of the size the query writes. Where the device does not know it, it stays at nought.
    let known = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut waves).cast(), size_of_val(&waves) as u32) }.is_ok();
    let mut small = D3D12_FEATURE_DATA_D3D12_OPTIONS4::default();
    // SAFETY: as above.
    let _ = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS4, (&raw mut small).cast(), size_of_val(&small) as u32) };
    let (nvidia, amd) = (said.VendorId == NVIDIA, said.VendorId == 0x1002);
    let maker = if nvidia { "nvidia" } else if amd { "amd" } else { "other" };
    let mut kind = format!("{maker}-{}", if known { waves.WaveLaneCountMax } else { 32 });
    let also = [
        (small.Native16BitShaderOpsSupported.as_bool(), "+half"),
        (is_blackwell_adapter(nvidia, name), "+blackwell"),
        (amd && larp_shader::emit::rdna2_device(said.DeviceId), "+rdna2"),
        (said.VendorId == 0x1002 && matches!(said.DeviceId, 0x7550 | 0x7590), "+rx9000"),
        (larp_gpu::runs_under_wine(), "+wine"),
        // Darner f45d664 (GPL-3.0-or-later). Keep existing DXR pack identities.
        (!can.traces(), "+without-rays"),
        (can.no_mesh(), "+without-mesh"),
    ];
    also.iter().filter(|(is, _)| *is).for_each(|(_, word)| kind += word);
    kind
}

/// Keep the boot-local identity and upload path out of the persistent preparation stamp.
#[derive(Debug)]
pub(super) struct Selected {
    pub(super) luid: u64,
    pub(super) description: String,
    pub(super) upload: String,
}

fn read(said: &str) -> Option<Result<Selected>> {
    let parse = |card: &str| {
        let mut parts = card.splitn(3, '\t');
        let id = parts.next().context("missing adapter LUID")?;
        Ok(Selected {
            luid: card::parse_luid(id).map_err(anyhow::Error::msg)?,
            upload: parts.next().context("missing upload path")?.to_owned(),
            description: parts.next().context("missing card description")?.to_owned(),
        })
    };
    said.lines().find_map(|line| {
        let can = line.strip_prefix(CAN).map(parse);
        can.or_else(|| line.strip_prefix(CANNOT).map(|why| Err(anyhow::anyhow!("{}", why.trim()))))
    })
}

pub(super) fn look() -> String {
    match find() {
        Ok(card) => format!("{CAN}{:016x}\t{}\t{}", card.luid, card.upload, card.description),
        Err(why) => format!("{CANNOT}{why}"),
    }
}

fn find() -> Result<Selected, String> {
    let mut refused = Vec::new();
    card::ask_windows();
    let options = card::options("", std::env::var("LARP_CVV").ok().as_deref(), std::env::var("LARP_ADAPTER").ok().as_deref());
    for (adapter, said) in card::in_turn(options.adapter)? {
        let name = card::name_of(&said);
        let luid = card::luid(said.AdapterLuid);
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: a live hardware adapter and room for one device.
        let made = unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) };
        let Some(device) = made.ok().and(device) else {
            refused.push(format!("{name} (LUID {luid:016x}) makes no Direct3D 12 device"));
            continue;
        };
        let (can, upload) = match card::check(&device, &said, options.cvv) {
            Ok(found) => found,
            Err(why) => {
                refused.push(format!("{name} (LUID {luid:016x}) {why}"));
                continue;
            }
        };
        // SAFETY: a plain query on the same adapter.
        let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0) as u64;
        let version: Vec<_> = (0..4).rev().map(|i| (driver >> (16 * i) & 0xffff).to_string()).collect();
        let description = format!("{name}, driver {}{KIND}{}", version.join("."), kind_of(&said, &name, &device, &can));
        let upload = format!("{}, MeshShaderTier={}, no_mesh={}", upload.description(), can.mesh_tier(), can.no_mesh());
        return Ok(Selected { luid, description, upload });
    }
    Err(if refused.is_empty() { "this PC has no graphics card".into() } else { refused.join("; ") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_comes_through_among_other_lines() {
        let selected = read("D3D12 runtime: x\ncard: fedcba9800000012\tWindows GPU_UPLOAD\tCard 1, driver 32.0, programs for amd-64\r\n").unwrap().unwrap();
        assert_eq!(selected.luid, 0xfedc_ba98_0000_0012);
        assert_eq!(selected.description, "Card 1, driver 32.0, programs for amd-64");
        assert_eq!(kind(&selected.description), "amd-64");
        assert!(read("card: 2\tx\tGPU").unwrap().is_err());
        assert!(read("card: 0011223344556677").unwrap().is_err());
        assert_eq!(read("no card: Card 1 lacks mesh shaders\n").unwrap().unwrap_err().to_string(), "Card 1 lacks mesh shaders");
        assert!(read("").is_none());
        assert_eq!((kind("Card 1, driver 32.0, programs for amd-64"), kind("Card 1")), ("amd-64", ""));
        // (Whatever this PC has: an answer, not a crash.)
        assert!(read(&look()).is_some());
        for kind in ["nvidia-32+half", "nvidia-32+half+without-rays", "nvidia-32+half+without-rays+without-mesh", "amd-64+half+rdna2", "other-16"] {
            assert_eq!(kind.parse::<larp_pack::Card>().unwrap().to_string(), kind);
        }
    }
}
