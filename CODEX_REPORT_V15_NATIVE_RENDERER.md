# V15 Native renderer integration

Verification date is December 31, 2026. Work was performed on `leek-build` from baseline `7076a6f708ec10761ecea9a22ee7f9859dc531a9`. All commits are local. No push, tag, deployment, website change, game launch or gameplay benchmark was performed.

## Architecture

Classic remains the default. The existing Graphite & Leek launcher now saves `launch.engine` as `classic` or `native`, displays Native component and preparation status, and offers Prepare, Rebuild and Stop controls. The existing artwork, themes and localization system are preserved. Native uses Leek Build window, overlay, log and output names.

The root workspace owns the starter, Classic runtime and the new `larp-pack`, `larp-shader-pack`, `larp-archive`, `larp-modman` and `larp-wide` crates. `native/` is a separate Cargo workspace containing `leek-game`, `leek-pc`, `leek-input`, `leek-overlay`, `leek-sound` and their supporting crates. Native pack emission and linking live in `crates/larp-shader-pack`. Native shader resources live in `crates/larp-pack/shaders/`.

The installation layout is shown below. Generated resources come from the player's own supported title files.

```text
leek_build.exe
leek_build-launcher.exe
native/
  leek_native.dll
  leek-native.exe
  D3D12/D3D12Core.dll
  leek_build.exe                 generated
  render.pack                   generated
  render.pipelines              generated
  prepared.txt                  generated preparation identity
```

The starter verifies the supported retail hash, required runtime files, Agility SDK version, disk headroom and adapter capabilities before preparation. Native is requested through the launcher, `LARP_ENGINE=native`, or `run --execute --engine native`. `--engine classic` explicitly selects Classic. Native errors explain the missing prerequisite and the option to select Classic. The engine stays fixed across a Classic restart.

The starter remains the lifecycle owner while Native runs. Stderr stage records drive launcher state. Native process identity, handles, startup failure reporting, cancellation, background preparation lock inheritance and stop races have regression coverage. A generated executable is recognized separately from the starter despite sharing its filename.

## Shader packs, preparation and memory

`render.pack` contains translated programs for the selected adapter family. Its recipe includes Native translator and replacement sources. Pack preparation reads shader containers from local archives, reuses matching completed work and journals interrupted work. The standalone capture reader streams records, limits a record to 64 MiB and binds resumed work to the capture input identity. Form-3 mesh/pixel pairing and masked quad emission have synthetic compilation coverage.

`render.pipelines` contains normalized pipeline descriptions assembled from observed and bundled lists. A truncated header or malformed first record is rebuilt. Native driver blobs and failure records are stored under `pipelines/pc`, separate from Classic driver caches. Preparation identity includes adapter, driver, runtime and source file identity, plus steady indirect light and leaves settings. Managed launches pin `LARP_PC_RENDER_PACK` to the validated pack.

On hosts with at most 16 GiB physical RAM, archive and shader translation concurrency is capped at four workers and reduced further by available RAM and commit. Driver preparation is capped at two workers with whole-pack prefetch disabled. A memory-pressure watchdog terminates the disposable compiler child at bounded private commit and low-memory thresholds. The parent retries suspect pipelines individually, records repeat failures for that driver identity and continues. Rebuild clears prior work only on the first attempt. These safeguards are tested, but cannot guarantee that unrelated processes or every driver will avoid exhausting system memory.

The CLI preparation forms are `prepare-shaders --native` and `prepare-shaders --native --rebuild`, with the supported game folder supplied through the usual argument or configuration. They were verified through tests without executing the starter against the installed game.

## Classic preservation

`crates/larp-shader`, root `shaders/`, Classic `shader-replace*` inputs and root `Cargo.toml` are unchanged against the original baseline. The root package version remains `0.1.0`, with application and launcher visible versions `1.2.0`.

The translation-key regression harness exercises the same checked-in translation table comparison as `shader-key --diff --require-equal`, without running the starter application. The required identity is `683148c121b73f9a` for 25,904 programs across NVIDIA, AMD, RDNA 2, RDNA 4 and AMD Wine profiles. Final verification results are recorded below.

`LARP_ALLOCATOR_POOL_OPT` now defaults off in local commit `a61322779`. `LARP_PRELOAD_16G_BALANCED` remains opt-in. The other verified V14 defaults and V13.2 opt-in settings are preserved. The expected commit reduction comes from the user's prior telemetry. This work includes no fresh RAM or FPS measurement.

The startup manifest gained 123 runtime-only environment registrations. Sensitive Classic identity inputs, including `LARP_PROMOTE_BINDINGS`, `LARP_MODS_DIR`, `LARP_NO_MODS` and `LARP_DLSS_INT8`, retain their existing treatment. `LARP_SUN_BLOCK` is an HLSL compile-time define.

## Settings, mods and graphics

Both engines share the title ID `7952987A`, settings, bindings and save location. Optional relative paths are normalized before changing the Native child's working directory. Launcher writes accept BOM-marked UTF-16 LE and BE shared settings, reject malformed input before overwriting it and preserve unchanged files byte-for-byte. Unknown keys and comments survive edits. Native maps the launcher's compact overlay selection to its mini mode while Classic keeps its existing value.

Native retains the mod loading and bridge discovery paths. Static checks cover the supported retail and bridge files. The exact outcomes and limits appear below.

Series S, Series X and PS5 Pro settings are forwarded. Native retains DLSS, Frame Generation, the optional `dlssg_sm86.dll` INT8 path and related module discovery. Tests and static review cover selection and forwarding. They do not establish image quality, generated frame pacing or module compatibility during gameplay. Existing safety clamps remain in place.

## Reproducible build environment

The checked tool versions were Rust and Cargo `1.98.1`, Node.js `24.18.0` and npm `11.16.0`.

Every Cargo invocation uses the following PowerShell environment. Native full tests use one test thread.

```powershell
$env:CL='/utf-8'
$env:CARGO_TARGET_DIR='E:\leek-test-target'
$env:TEMP='E:\leek-temp'
$env:TMP='E:\leek-temp'
$env:CARGO_BUILD_JOBS='2'
$env:RUST_TEST_THREADS='2'
```

The build shell also cleared an inherited `PSModulePath` so child Windows PowerShell sessions could derive their own module paths. The cache checksum test now uses .NET directly and no longer depends on that shell correction.

Run the two workspace command groups sequentially when using this shared target directory. An interleaved verification run replaced the Native `larp-opus` dependency artifact with the root workspace's artifact after Native unit tests started. Native input and sound consumers then failed rustdoc dependency resolution. Fingerprint inspection confirmed the overwrite. Final Native verification runs after the root queue finishes, retaining doc-tests and the normal production sources.

The root commands follow.

```powershell
cargo test --workspace --no-fail-fast
cargo test --locked -p larp --bin leek_build shader_key_diff_matches_checked_in_translation_table -- --nocapture
cargo build --locked --release -p larp-pack --bin make-pack
cargo build --locked --release -p larp --bin leek_build
```

The Native commands run from `native/`. The library and maker are built in separate invocations because they share intermediate crate identity.

```powershell
$env:RUST_TEST_THREADS='1'
cargo test --locked --workspace --no-fail-fast
cargo build --locked --release -p leek-game --lib
cargo build --locked --release -p leek-game --bin leek-native
```

The launcher frontend commands run from `launcher/`. Backend commands run from `launcher/src-tauri/` with the same Cargo environment and `RUST_TEST_THREADS=2`.

```powershell
npm.cmd test
npm.cmd run build
cargo test --locked
cargo build --locked --release
```

The static retail tests run from `native/`, with `LEEK_RETAIL_PE` and `LEEK_BRIDGE_PE` pointing at the authorized local files.

```powershell
cargo test --locked -p leek-pc --lib retail_tests:: -- --include-ignored --nocapture
```

## Verification results

| Check | Passed | Failed | Ignored | Exit |
| --- | ---: | ---: | ---: | ---: |
| Root workspace, including Classic and pack crates | 5,789 | 0 | 125 | 0 |
| Native workspace, final sequential run | 3,791 | 0 | 207 | 0 |
| Launcher Tauri backend | 522 | 0 | 8 | 0 |
| Launcher frontend | 392 | 0 | 0 | 0 |
| Static retail and bridge tests | 3 | 0 | 0 | 0 |
| Separate final Classic translation-key check | 1 | 0 | 0 | 0 |

Counts are per command and overlap where the root workspace includes the same target. Existing ignored asset, hardware and benchmark tests were retained. No test was disabled to make verification pass. The final key check printed `683148c121b73f9a`, five profiles and 25,904 programs. TypeScript/Vite production compilation also completed with exit code zero.

All five final release build commands completed with exit code zero. A read-only PE inspection confirmed AMD64 PE32+ for every output. `leek_native.dll` exports `leek_start`, `leek_story_subscribe_v1`, `leek_handset_geometry_v1` and `leek_handset_texture_v1`, with export module name `leek_native.dll`. Inspected import modules, imported symbols, export names and delay imports contain no Tequila or VODKA names. The Classic executable exports SDK version 620 and path `.\D3D12\`.

The frontend completed 392 tests with zero failures and a successful TypeScript/Vite production build. Static retail verification completed three tests with zero failures. All 84 Native entry signatures matched retail BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`. Bridge BLAKE3 `fbbf7aff92af21df1af66701a7ff14e45473fb39b94a1d33b910120af9d8972a` had 19 file-backed sections and no literal RVA or VA references into those 84 entry spans. This static scan cannot exclude dynamically computed hooks or other runtime mod conflicts.

During verification, regression tests were corrected for NVIDIA cached PSO blobs that differ byte-for-byte while remaining independently reusable, and for the distinction between direct shared arena contents and a separately copied tail. Real GPU execution checks remain. The Classic cache compatibility test now hashes through .NET directly so inherited PowerShell module search paths cannot break checksum verification. An initial source-snapshot mismatch was resolved by rebuilding the test after source whitespace cleanup.

The corrected shipped-replacement checksum test also passed with `PSModulePath` deliberately pointing to an unavailable fixture directory. This isolates the original host module-discovery failure from checksum correctness.

## Artifacts and external dependencies

Release outputs are `E:\leek-test-target\release\leek_build.exe`, `E:\leek-test-target\release\leek_native.dll`, `E:\leek-test-target\release\leek-native.exe`, `E:\leek-test-target\release\make-pack.exe` and `E:\leek-test-target\release\leek_build-launcher.exe`. The frontend output is `launcher/dist/`. These build products are outside the committed source change or ignored.

Native requires Microsoft Agility SDK **620**, installed as `native/D3D12/D3D12Core.dll`. The existing local distribution copy reports version `1.620.2.0`. It is an external runtime dependency. No runtime DLLs, executables or installed player files were committed or deployed. The generated game executable, pack and pipeline cache have deliberately not been produced from the installed game during this task.

Embedded upstream `.dxil`, `.dxbc`, static metadata, normalized pipeline descriptions, artwork and licensed fonts are required source resources and are included. Player caches, game assets, personal settings, dumps and saves are excluded. The reference clone remains outside the repository.

## Remaining validation boundaries

The host RTX 3060 with driver `32.0.15.9571` exposes neither a usable CPU-visible local heap nor the required ReBAR upload path. Real staged upload tests pass with `LARP_PC_RENDER_SHARED=1`. Tests may enable staged uploads automatically when the setting is absent. The shipped starter and DLL require explicit opt-in, or an available supported local upload path, and otherwise report the prerequisite failure. Enabling ReBAR or Above 4G decoding depends on the player's system. Staging can affect performance and was not benchmarked.

No application executable, generated game, retail executable or gameplay benchmark was launched. Live Classic/Native switching, a complete pack from the installed game, visual parity, long sessions, save behavior during gameplay, INT8 Frame Generation output, runtime bridge coexistence and AMD hardware remain unverified. No FPS, RAM, latency or image-quality improvement is claimed. Build warnings retained from upstream and informational linker messages are distinguished from test failures in the command logs.

## Provenance

The port uses Tequila `v1.0.0`, commit `e5ae11a553eb8b06925acf306d99958245f9bce5`. `ATTRIBUTION.md` credits Darner and TrustNo1, Hustler and CoinTosser, recompdev and Xmarc, VK and skuzadev, LMB and contributors. Upstream attribution and the AMD notice are retained. Protocol tokens and compatibility filenames that include historical project names remain where required by their ABI. User-visible Native branding uses Leek Build.
