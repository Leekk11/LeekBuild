//! FPS & Crash Doctor: parses the latest play session from `launcher.log`
//! and safely backs up / resets the shader cache when users hit startup stalls.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::config::Config;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorRecommendation {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub action: Option<String>,
    pub action_label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReport {
    pub found: bool,
    pub version: Option<String>,
    pub console: Option<String>,
    pub resolution: Option<String>,
    pub gameplay_seconds: u32,
    pub fps_min: Option<f32>,
    pub fps_p10: Option<f32>,
    pub fps_p50: Option<f32>,
    pub fps_mean: Option<f32>,
    pub fps_p90: Option<f32>,
    pub fps_max: Option<f32>,
    pub frame_ms_med: Option<f32>,
    pub frame_ms_p95: Option<f32>,
    pub frame_ms_p99: Option<f32>,
    pub hitches: u32,
    pub hitches_per_min: Option<f32>,
    pub dominant_hitch: Option<String>,
    pub prep_med_ms: Option<f32>,
    pub thin_med_ms: Option<f32>,
    pub max_ram_mb: Option<u64>,
    pub min_commit_free_mb: Option<u64>,
    pub lazy_saved_mb: Option<u64>,
    pub copies_mb: Option<u64>,
    pub evicted_mb: Option<u64>,
    pub errors: u32,
    pub last_error: Option<String>,
    pub bottleneck: String,
    pub summary: String,
    pub recommendations: Vec<DoctorRecommendation>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderCacheResetResult {
    pub cleared: bool,
    pub active_dir: PathBuf,
    pub backup_dir: Option<PathBuf>,
    pub moved_bytes: u64,
    pub moved_files: u64,
}

impl SessionReport {
    fn empty() -> Self {
        Self {
            found: false,
            version: None,
            console: None,
            resolution: None,
            gameplay_seconds: 0,
            fps_min: None,
            fps_p10: None,
            fps_p50: None,
            fps_mean: None,
            fps_p90: None,
            fps_max: None,
            frame_ms_med: None,
            frame_ms_p95: None,
            frame_ms_p99: None,
            hitches: 0,
            hitches_per_min: None,
            dominant_hitch: None,
            prep_med_ms: None,
            thin_med_ms: None,
            max_ram_mb: None,
            min_commit_free_mb: None,
            lazy_saved_mb: None,
            copies_mb: None,
            evicted_mb: None,
            errors: 0,
            last_error: None,
            bottleneck: "none".into(),
            summary: "No gameplay session found in launcher.log yet. Play a short run to see FPS, hitches and bottleneck diagnosis.".into(),
            recommendations: Vec::new(),
        }
    }
}

pub fn analyze_logs_dir(logs_dir: &Path, config: &Config) -> SessionReport {
    for name in ["launcher.log", "launcher.log.1"] {
        let path = logs_dir.join(name);
        if let Ok(bytes) = fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            let report = parse_latest_session(&text, config);
            if report.found {
                return report;
            }
        }
    }
    SessionReport::empty()
}

fn extract_quoted<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn extract_f64(line: &str, key: &str) -> Option<f64> {
    let mut start = 0;
    while let Some(pos) = line[start..].find(key) {
        let idx = start + pos;
        let boundary_ok = idx == 0
            || !line.as_bytes()[idx - 1].is_ascii_alphanumeric()
                && line.as_bytes()[idx - 1] != b'_';
        if boundary_ok {
            let rest = &line[idx + key.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(rest.len());
            if end > 0
                && let Ok(v) = rest[..end].parse::<f64>()
            {
                return Some(v);
            }
        }
        start = idx + key.len();
    }
    None
}

fn extract_after_num(line: &str, needle: &str) -> Option<f64> {
    let idx = line.find(needle)?;
    let rest = line[idx + needle.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<f64>().ok()
}

fn percentile(sorted: &[f32], p: f32) -> Option<f32> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() as f32) * p).floor() as usize;
    Some(sorted[idx.min(sorted.len() - 1)])
}

fn median(vals: &mut [f32]) -> Option<f32> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    Some(vals[vals.len() / 2])
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

pub fn parse_latest_session(text: &str, config: &Config) -> SessionReport {
    let lines: Vec<&str> = text.lines().collect();
    let mut starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            (l.contains("leek_build build version=") || l.contains("vodka build version="))
                .then_some(i)
        })
        .collect();
    if starts.is_empty() {
        return SessionReport::empty();
    }

    // Prefer the latest session that actually had 3D gameplay frames; otherwise fall back to the latest session.
    let mut chosen = *starts.last().unwrap();
    for &s in starts.iter().rev() {
        let end = starts
            .iter()
            .copied()
            .find(|&next| next > s)
            .unwrap_or(lines.len());
        let has_gameplay = lines[s..end].iter().any(|l| {
            l.contains("times between presents over ")
                && extract_after_num(l, "median ").is_some_and(|m| m >= 15.5)
        });
        if has_gameplay {
            chosen = s;
            break;
        }
    }
    starts.push(lines.len());
    let next_start = starts
        .iter()
        .copied()
        .find(|&next| next > chosen)
        .unwrap_or(lines.len());
    let seg = &lines[chosen..next_start];

    let version = extract_quoted(seg[0], "version=\"").map(str::to_owned);
    let mut console = None;
    let mut resolution = None;
    let mut fps_samples: Vec<f32> = Vec::new();
    let mut frame_meds: Vec<f32> = Vec::new();
    let mut frame_p95s: Vec<f32> = Vec::new();
    let mut frame_p99s: Vec<f32> = Vec::new();

    let mut hitches: u32 = 0;
    let mut prep_vals: Vec<f32> = Vec::new();
    let mut thin_vals: Vec<f32> = Vec::new();
    let mut gpu_wait_hitches: u32 = 0;
    let mut pso_hitches: u32 = 0;
    let mut res_hitches: u32 = 0;
    let mut dom_counts: [(&'static str, u32); 7] = [
        ("thin_wait", 0),
        ("other_title", 0),
        ("prep", 0),
        ("present", 0),
        ("gpu_wait", 0),
        ("pso", 0),
        ("residency", 0),
    ];

    let mut max_ram_mb: Option<u64> = None;
    let mut min_commit_free_mb: Option<u64> = None;
    let mut lazy_saved_mb: Option<u64> = None;
    let mut copies_mb: Option<u64> = None;
    let mut evicted_mb: Option<u64> = None;
    let mut errors: u32 = 0;
    let mut last_error: Option<String> = None;

    for &line in seg {
        if console.is_none()
            && let Some(idx) = line.find("[stdout] console")
        {
            let v = line[idx + "[stdout] console".len()..].trim();
            if !v.is_empty() {
                console = Some(v.to_owned());
            }
        }
        if resolution.is_none() && line.contains("output size this run:") {
            if let Some(idx) = line.find("output size this run:") {
                let rest = line[idx + "output size this run:".len()..].trim();
                if let Some(tok) = rest.split_whitespace().next() {
                    resolution = Some(tok.to_owned());
                }
            }
        }
        if line.contains("times between presents over ") {
            if let (Some(frames), Some(med), Some(p95), Some(p99), Some(total_us)) = (
                extract_after_num(line, "times between presents over "),
                extract_after_num(line, "median "),
                extract_after_num(line, "95th percentile "),
                extract_after_num(line, "99th "),
                extract_after_num(line, "total interval "),
            ) && med >= 15.5
                && frames >= 20.0
                && total_us > 0.0
            {
                let fps = (frames / (total_us / 1_000_000.0)) as f32;
                fps_samples.push(fps);
                frame_meds.push(med as f32);
                frame_p95s.push(p95 as f32);
                frame_p99s.push(p99 as f32);
            }
        } else if line.contains("hitch: frame interval exceeded") {
            hitches += 1;
            let dt = extract_f64(line, "dt_ms=").unwrap_or(0.0);
            let prep = extract_f64(line, "prep_ms=").unwrap_or(0.0);
            let pre_prep = extract_f64(line, "pre_prep_ms=").unwrap_or(0.0);
            let thin = extract_f64(line, "thin_wait_ms=").unwrap_or(0.0);
            let present = extract_f64(line, "present_ms=").unwrap_or(0.0);
            let dlssfg = extract_f64(line, "dlssfg_ms=").unwrap_or(0.0);
            let gpu = extract_f64(line, "gpu_wait_ms=").unwrap_or(0.0);
            let pso = extract_f64(line, "pso_wait_ms=").unwrap_or(0.0);
            let res = extract_f64(line, "residency_ms=").unwrap_or(0.0);
            let reflex = extract_f64(line, "reflex_ms=").unwrap_or(0.0);
            let fwait = extract_f64(line, "frame_wait_ms=").unwrap_or(0.0);
            let making = extract_f64(line, "making=").unwrap_or(0.0);
            prep_vals.push(prep as f32);
            thin_vals.push(thin as f32);
            if gpu >= 10.0 {
                gpu_wait_hitches += 1;
            }
            if pso >= 5.0 || making >= 1.0 {
                pso_hitches += 1;
            }
            if res >= 5.0 {
                res_hitches += 1;
            }
            let known = prep + pre_prep + thin + present + dlssfg + gpu + pso + res + reflex + fwait;
            let other = (dt - known).max(0.0);
            let candidates = [
                (0usize, thin),
                (1, other),
                (2, prep + pre_prep),
                (3, present),
                (4, gpu),
                (5, pso),
                (6, res),
            ];
            if let Some(&(best_idx, _)) = candidates.iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
                dom_counts[best_idx].1 += 1;
            }
        } else if line.contains("card memory summary") {
            if let Some(v) = extract_f64(line, "ram_mb=").map(|x| x.round() as u64) {
                max_ram_mb = Some(max_ram_mb.map_or(v, |prev| prev.max(v)));
            }
            if let Some(v) = extract_f64(line, "pc_commit_free_mb=").map(|x| x.round() as u64) {
                min_commit_free_mb = Some(min_commit_free_mb.map_or(v, |prev| prev.min(v)));
            }
            if let Some(v) = extract_f64(line, "lazy_saved_mb=").map(|x| x.round() as u64)
                && v > 0
            {
                lazy_saved_mb = Some(lazy_saved_mb.map_or(v, |prev| prev.max(v)));
            }
            if let Some(v) = extract_f64(line, "evicted_held_mb=").map(|x| x.round() as u64) {
                evicted_mb = Some(evicted_mb.map_or(v, |prev| prev.max(v)));
            }
            if let Some(v) = extract_after_num(line, "Copies ").map(|x| x.round() as u64) {
                copies_mb = Some(copies_mb.map_or(v, |prev| prev.max(v)));
            }
        } else if line.contains(" ERROR ")
            || line.contains("PANIC")
            || line.contains("0xC0000005")
            || line.contains("DXGI_ERROR_DEVICE_REMOVED")
        {
            errors += 1;
            let trimmed = line.trim();
            last_error = Some(trimmed.chars().take(180).collect());
        }
    }

    let gameplay_seconds = (fps_samples.len() as u32) * 5;
    fps_samples.sort_by(|a, b| a.total_cmp(b));
    let fps_min = fps_samples.first().copied().map(round1);
    let fps_max = fps_samples.last().copied().map(round1);
    let fps_p10 = percentile(&fps_samples, 0.10).map(round1);
    let fps_p50 = percentile(&fps_samples, 0.50).map(round1);
    let fps_p90 = percentile(&fps_samples, 0.90).map(round1);
    let fps_mean = (!fps_samples.is_empty())
        .then(|| round1(fps_samples.iter().sum::<f32>() / fps_samples.len() as f32));

    let frame_ms_med = median(&mut frame_meds).map(round1);
    let frame_ms_p95 = median(&mut frame_p95s).map(round1);
    let frame_ms_p99 = median(&mut frame_p99s).map(round1);
    let prep_med_ms = median(&mut prep_vals).map(round1);
    let thin_med_ms = median(&mut thin_vals).map(round1);
    let hitches_per_min = (gameplay_seconds >= 30)
        .then(|| round1(hitches as f32 / (gameplay_seconds as f32 / 60.0)));

    let dominant_hitch = dom_counts
        .iter()
        .filter(|&&(_, c)| c > 0)
        .max_by_key(|&&(_, c)| c)
        .map(|&(k, _)| k.to_owned());

    // Classify primary bottleneck and synthesize concrete 1-click fixes.
    let mut recommendations = Vec::new();
    let low_commit = min_commit_free_mb.is_some_and(|mb| mb < 1500);
    let high_vram_pressure = evicted_mb.is_some_and(|mb| mb > 0) || res_hitches >= 3;
    let large_copies = copies_mb.is_some_and(|mb| mb >= 900);
    let heavy_cpu_hitches = dominant_hitch
        .as_deref()
        .is_some_and(|d| matches!(d, "thin_wait" | "other_title" | "prep"))
        && hitches >= 8;

    let bottleneck = if errors > 0 {
        "crash"
    } else if low_commit {
        "ram"
    } else if high_vram_pressure {
        "vram"
    } else if pso_hitches >= 5 && pso_hitches * 4 >= hitches.max(1) {
        "pso"
    } else if gpu_wait_hitches >= 4 {
        "gpu"
    } else if heavy_cpu_hitches {
        "cpu"
    } else {
        "ok"
    }
    .to_owned();

    if errors > 0 {
        recommendations.push(DoctorRecommendation {
            id: "shader-cache-reset".into(),
            title: "Errors detected in last session".into(),
            detail: last_error
                .clone()
                .unwrap_or_else(|| "Resetting the shader cache with backup often fixes startup crashes.".into()),
            action: Some("clear-shader-cache".into()),
            action_label: Some("Reset shader cache (backup)".into()),
        });
    }
    if low_commit && !config.launch.lazy_commit {
        recommendations.push(DoctorRecommendation {
            id: "enable-lazy-commit".into(),
            title: "Low free Windows commit detected".into(),
            detail: format!(
                "Free commit dropped to {} MB. Enabling XMem Lazy Commit saves 3–7 GB of Windows commit on 16 GB RAM PCs.",
                min_commit_free_mb.unwrap_or(0)
            ),
            action: Some("enable-lazy-commit".into()),
            action_label: Some("Enable Lazy Commit".into()),
        });
    }
    if large_copies && !config.launch.copy_slab_trim {
        recommendations.push(DoctorRecommendation {
            id: "enable-copy-trim".into(),
            title: "Copies VRAM pool grew above 900 MB".into(),
            detail: format!(
                "Copies pool reached {} MB. Aggressive Copy-Slab Trim releases idle copy slabs after 1 s instead of 30 s.",
                copies_mb.unwrap_or(0)
            ),
            action: Some("enable-copy-trim".into()),
            action_label: Some("Enable Copy-Slab Trim".into()),
        });
    }
    if heavy_cpu_hitches && !config.launch.subrender_balance {
        recommendations.push(DoctorRecommendation {
            id: "enable-subrender-balance".into(),
            title: "CPU thread contention on thin_wait / subrender".into(),
            detail: "Enabling 6C/12T CPU Balance prevents subrender priority boosts from starving thin command translators.".into(),
            action: Some("enable-subrender-balance".into()),
            action_label: Some("Enable CPU Balance".into()),
        });
    }
    if high_vram_pressure && config.launch.console != "series-s" {
        recommendations.push(DoctorRecommendation {
            id: "apply-low-vram".into(),
            title: "VRAM pressure / evictions detected".into(),
            detail: "Switch to the sharp 6–8 GB VRAM preset (Series S + FSR Balanced + safe effect trims without blurry textures).".into(),
            action: Some("apply-low-vram".into()),
            action_label: Some("Apply 6–8 GB VRAM preset".into()),
        });
    }
    if pso_hitches >= 5 {
        recommendations.push(DoctorRecommendation {
            id: "clear-shader-cache-pso".into(),
            title: "Frequent shader compilation during gameplay".into(),
            detail: format!(
                "{pso_hitches} hitches occurred while compiling PSOs. Run shader preparation or reset a corrupted cache."
            ),
            action: Some("clear-shader-cache".into()),
            action_label: Some("Reset shader cache (backup)".into()),
        });
    }

    let summary = match bottleneck.as_str() {
        "crash" => format!("Last session logged {errors} error(s). Check diagnostics or reset shader cache."),
        "ram" => format!(
            "RAM / commit pressure was the main bottleneck (min free commit {} MB).",
            min_commit_free_mb.unwrap_or(0)
        ),
        "vram" => "VRAM pressure / residency stalls limited frame pacing.".into(),
        "pso" => format!("Live shader compilation contributed to {pso_hitches} hitches."),
        "gpu" => "GPU wait was the primary limiter in the last run.".into(),
        "cpu" => format!(
            "CPU translation / frame prep led hitches (thin median {} ms, prep median {} ms).",
            thin_med_ms.unwrap_or(0.0),
            prep_med_ms.unwrap_or(0.0)
        ),
        _ => {
            if let Some(p50) = fps_p50 {
                format!("Clean run: {p50:.1} median real FPS, {hitches} hitch(es), 0 errors.")
            } else {
                "Last run was too short for full gameplay metrics, 0 errors logged.".into()
            }
        }
    };

    SessionReport {
        found: true,
        version,
        console,
        resolution,
        gameplay_seconds,
        fps_min,
        fps_p10,
        fps_p50,
        fps_mean,
        fps_p90,
        fps_max,
        frame_ms_med,
        frame_ms_p95,
        frame_ms_p99,
        hitches,
        hitches_per_min,
        dominant_hitch,
        prep_med_ms,
        thin_med_ms,
        max_ram_mb,
        min_commit_free_mb,
        lazy_saved_mb,
        copies_mb,
        evicted_mb,
        errors,
        last_error,
        bottleneck,
        summary,
        recommendations,
    }
}

fn dir_stats(path: &Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                files += 1;
            } else if meta.is_dir() {
                let (b, f) = dir_stats(&p);
                bytes = bytes.saturating_add(b);
                files = files.saturating_add(f);
            }
        }
    }
    (bytes, files)
}

/// Safely moves the active shader cache (`cache/shaders` or `cache/nomesh/shaders`)
/// to a timestamped sibling backup folder and recreates a clean empty `shaders` dir.
pub fn reset_shader_cache_with_backup(config: &Config) -> Result<ShaderCacheResetResult> {
    let base_cache = &config.paths.cache_dir;
    if base_cache.as_os_str().is_empty() {
        bail!("Cache folder is not configured.");
    }
    let effective_cache = if config.launch.nomesh {
        base_cache.join("nomesh")
    } else {
        base_cache.clone()
    };
    let active_dir = effective_cache.join("shaders");
    if !active_dir.exists() {
        fs::create_dir_all(&active_dir)
            .with_context(|| format!("Creating {}", active_dir.display()))?;
        return Ok(ShaderCacheResetResult {
            cleared: false,
            active_dir,
            backup_dir: None,
            moved_bytes: 0,
            moved_files: 0,
        });
    }
    let (moved_bytes, moved_files) = dir_stats(&active_dir);
    if moved_files == 0 {
        return Ok(ShaderCacheResetResult {
            cleared: false,
            active_dir,
            backup_dir: None,
            moved_bytes: 0,
            moved_files: 0,
        });
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let backup_dir = effective_cache.join(format!("shaders.backup-{stamp}"));
    fs::rename(&active_dir, &backup_dir).with_context(|| {
        format!(
            "Moving shader cache {} to backup {}",
            active_dir.display(),
            backup_dir.display()
        )
    })?;
    fs::create_dir_all(&active_dir)
        .with_context(|| format!("Recreating {}", active_dir.display()))?;
    Ok(ShaderCacheResetResult {
        cleared: true,
        active_dir,
        backup_dir: Some(backup_dir),
        moved_bytes,
        moved_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gameplay_fps_hitches_and_recommendations() {
        let log = r#"
[stderr] 2026-12-28T18:37:43.000Z  INFO leek_build: leek_build build version="1.1.5" build="LEEK-BUILD-ID:abc;"
[stdout] console        Xbox Series S
[stdout] resolution     the title's output size this run: 1920x1080 from LARP_RESOLUTION
[stderr] 2026-12-28T18:38:00.000Z  INFO larp_gpu::host: times between presents over 150 frames: shortest 24.0 ms, median 33.0, 95th percentile 39.5, 99th 43.0, longest 55.0; change from one to the next: median 1.2 ms; total interval 5000000 us
[stderr] 2026-12-28T18:38:05.000Z  INFO larp_gpu::host: times between presents over 160 frames: shortest 22.0 ms, median 31.0, 95th percentile 37.0, 99th 40.0, longest 48.0; change from one to the next: median 1.0 ms; total interval 5000000 us
[stderr] 2026-12-28T18:38:10.000Z  WARN larp_gpu::host: hitch: frame interval exceeded threshold dt_ms=85.0 present_ms=0.2 dlssfg_ms=0.2 prep_ms=10.5 pre_prep_ms=0.5 gpu_wait_ms=0.0 thin_wait_ms=42.0 reflex_ms=0.0 frame_wait_ms=0.0 heapfeed_ms=0.0 pso_wait_ms=0.0 residency_ms=0.0 making=0
[stderr] 2026-12-28T18:38:12.000Z  INFO larp_gpu::cardmem: card memory summary pools=Textures 1800, Streamed 1200, Copies 1050, Geometry 900 ram_mb=10800 pc_commit_free_mb=800 lazy_reserved_mb=4096 lazy_committed_mb=1024 lazy_saved_mb=3072 evicted_held_mb=0
"#;
        let report = parse_latest_session(log, &Config::default());
        assert!(report.found);
        assert_eq!(report.version.as_deref(), Some("1.1.5"));
        assert_eq!(report.console.as_deref(), Some("Xbox Series S"));
        assert_eq!(report.resolution.as_deref(), Some("1920x1080"));
        assert_eq!(report.gameplay_seconds, 10);
        assert_eq!(report.fps_min, Some(30.0));
        assert_eq!(report.fps_max, Some(32.0));
        assert_eq!(report.hitches, 1);
        assert_eq!(report.dominant_hitch.as_deref(), Some("thin_wait"));
        assert_eq!(report.min_commit_free_mb, Some(800));
        assert_eq!(report.lazy_saved_mb, Some(3072));
        assert_eq!(report.copies_mb, Some(1050));
        assert_eq!(report.bottleneck, "ram");
        assert!(report.recommendations.iter().any(|r| r.id == "enable-lazy-commit"));
        assert!(report.recommendations.iter().any(|r| r.id == "enable-copy-trim"));
    }

    #[test]
    fn shader_cache_reset_moves_files_to_timestamped_backup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let shaders = dir.path().join("shaders");
        fs::create_dir_all(&shaders)?;
        fs::write(shaders.join("blob.bin"), vec![7u8; 4096])?;
        let mut cfg = Config::default();
        cfg.paths.cache_dir = dir.path().to_path_buf();
        let res = reset_shader_cache_with_backup(&cfg)?;
        assert!(res.cleared);
        assert_eq!(res.moved_files, 1);
        assert_eq!(res.moved_bytes, 4096);
        assert!(res.active_dir.is_dir());
        assert!(res.backup_dir.as_ref().unwrap().join("blob.bin").is_file());
        assert!(!res.active_dir.join("blob.bin").exists());
        Ok(())
    }
}
