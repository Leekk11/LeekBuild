# V17 Experimental Native NoMesh (`LARP_NATIVE_NOMESH=1`) Report

**Branch:** `leek-build` (base `960df6e2c`)  
**Scope:** Experimental compute-based mesh shader emulation (`CS -> Scratch Arena -> Unpack VS -> PS`) for Native Direct3D 12 renderer on GPUs lacking hardware `D3D12_MESH_SHADER_TIER_1` (e.g., GTX 10/16 Pascal/Turing, AMD RX 5000 RDNA 1), plus forced test mode (`LARP_NATIVE_NOMESH=1`) on mesh-capable adapters (RTX 3060+).

---

## Architecture Summary

1. **Mode Selection & Adapter Probing (`apps/larp/src/native/card.rs`, `native/crates/leek-pc/src/render/card.rs`)**
   - `LARP_NATIVE_NOMESH`: `0`/`off`/`false` disables emulation, `1`/`on`/`true`/`yes` forces emulation even on mesh-capable GPUs, and unset/`auto` auto-enables emulation when `D3D12_OPTIONS7.MeshShaderTier < D3D12_MESH_SHADER_TIER_1`.
   - Raw `MeshShaderTier` is always reported truthfully in logs and never faked; remaining D3D12 requirements (Shader Model 6.6, Resource Binding Tier 3, Tiled Resources Tier 2, Enhanced Barriers, and GPU upload heaps / ReBAR) are still strictly validated.

2. **Checked Scratch Wire Format & Chunk Planner (`crates/larp-shader-pack/src/nomesh.rs`)**
   - Shared `Layout` and `Chunk` planner with checked arithmetic, 256-byte per-group alignment, group count header (`vertex_count`, `primitive_count`), packed `u8x3` triangle index words with bit-31 primitive-cull encoding, per-vertex `OSG1` rows, and per-primitive `PSG1` rows.
   - `Layout::capacity` and `Layout::chunks` enforce both the D3D12 65,535-group `Dispatch` limit and bounded scratch VRAM capacity (`u32` byte addressing and `DrawInstanced` vertex count limits).

3. **Mesh -> Compute Producer, Unpack VS, Linkage & Indirect Prep (`crates/larp-shader-pack/src/emit/nomesh.rs`, `crates/larp-pack/src/nomesh.rs`)**
   - `translate_nomesh`: validates `OSG1`/`PSG1` signature masks, contiguous allocation, unique `float4 SV_Position`, thread count, topology, and LDS bounds; emits a `cs_6_6` producer writing to private root UAV `u251, space1` with `USER_GROUP_BASE` (`b251, space1`) plus a companion `vs_6_6` unpack shader reading `t251, space1` via `SV_VertexID`.
   - Flattens `PSG1` per-primitive attributes onto all 3 vertices of each triangle and collapses pruned/culled triangles to degenerate zero-area clips so linked Pixel Shaders require neither Mesh Shader hardware nor `SV_Barycentrics`.
   - `link_nomesh`: emits dedicated `LINKED` (form 99) unpack vertex shader variants whenever a Pixel Shader's `ISG1` register/column layout differs from the default unpack `OSG1`.
   - `nomesh_prep`: emits a `cs_6_6` GPU-side indirect preparation kernel (`PREP`, form 98, hash 0) validating 1-D indirect `(x, y, z)` arguments, clamping `x` to scratch arena capacity, emitting `(DispatchArgs, DrawArgs, clamp_flag)` with diagnostic readback.

4. **Pack Storage, Cache Isolation & Hardware-Mesh Invariance (`crates/larp-pack/src/lib.rs`, `hardware.rs`, `apps/larp/src/native/programs.rs`, `prepare.rs`)**
   - Added `Card::no_mesh` (`+without-mesh`) beside `Card::no_rays` (`+without-rays`).
   - Isolated all Native NoMesh artifacts (`render.pack`, `render.pipelines`, `prepared*.txt`, pipeline cache) inside `native/nomesh/` so toggling NoMesh never overwrites or invalidates hardware-mesh Native caches.
   - `crates/larp-pack/src/hardware.rs` preserves the exact `960df6e2c` hardware-mesh `render.pack` recipe digest (`de7c1c25a81ae112751053b25d664370866519e4cf41209174e89c418dd0540b`), keeping existing hardware-mesh packs 100% compatible without rebuilds.

5. **Native Runtime Emulation (`native/crates/leek-pc/src/render/{pack,rootsig,pipelines,prepare,mesh_draw,recorder,shelf,start}.rs`)**
   - Private pack forms `PRODUCER=96`, `UNPACK=97`, `PREP=98`, `LINKED=99` bypass hardware-only `Stage::Mesh` overrides/mods so MS DXIL never enters a NoMesh pipeline.
   - `rootsig.rs` and `pipelines.rs` compile, cache, and reload all three private states (`Prep CS`, `Producer CS`, `Unpack VS+PS`) without `D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS` and without `DENY_VERTEX_SHADER_ROOT_ACCESS`.
   - `mesh_draw.rs` + `recorder.rs` (`emulate_mesh`): executes direct (`Work::Groups`) and indirect (`Work::Indirect { kind: 3 }`) mesh draws over a bounded 64 MiB queue-owned scratch arena with Enhanced Barriers (`COMPUTE_SHADING/UAV -> VERTEX_SHADING/SRV -> COMPUTE_SHADING/UAV`), full mesh & pixel binding parity, deferred RT structure synchronization, and structured clamp diagnostics.

6. **Launcher Integration (`launcher/`)**
   - Added opt-in `nativeNomesh` (`LARP_NATIVE_NOMESH=1`, registered in `MANAGED_LARP_ENV_KEYS`), exposed in the Native settings section across all 14 locales, with full Rust & JS contract test coverage.

---

## Verified Test Results

| Suite | Result | Notes |
|---|---|---|
| `larp-shader-pack --test nomesh_compiler` | **3 / 3 passed** | DXIL validator (`dxil.dll`) verified `cs_6_6`, `vs_6_6`, linked `vs_6_6`, `prep cs_6_6`, CBV/SRV/Texture/Sampler retention, and unmodified MS output |
| `larp-shader-pack --lib nomesh::` | **3 / 3 passed** | Scratch alignment, metadata bounds, chunk planner |
| `larp-shader-pack --features host --test nomesh` (**NVIDIA GeForce RTX 3060**) | **1 / 1 passed** (6/6 GPU readback cases) | Direct 1-group (`1.0`), direct 5-group multi-chunk (`325.0`), indirect 2-group (`34.0`), indirect `u32::MAX` clamped (`34.0`, `flag=1`), invalid `[1,2,1]` (`0.0`, `flag=1`), zero `[0,1,1]` (`0.0`, `flag=0`) — all 64 pixels exact |
| `larp-shader-pack --features host --test nomesh` (**Microsoft WARP**, `LARP_WARP=1`) | **1 / 1 passed** (6/6 software readback cases) | Pixel-exact match with hardware RTX 3060 |
| `larp-pack` unit tests | **31 / 31 passed** (1 ignored local-archive test) | Includes `hardware::nomesh_hardware_recipe_sources_match_960df6e2c` and `nomesh_private_forms_validate_and_never_serialize_an_ms` |
| `apps/larp` (`native::`) | **67 / 67 passed** | Includes adapter probe and disjoint `native/nomesh/` artifact tests |
| `leek-pc` targeted suites (`--test-threads=1`) | **123 / 123 passed** | `nomesh` (7/7, incl. 3-PSO compile/cache/reopen), `rootsig` (16/16), `card` (26/26), `pack` (23/23), `shelf` (1/1), `pipelines` (50/50) |
| `launcher/src-tauri` | **522 / 522 passed** (8 ignored) | Includes `LARP_NATIVE_NOMESH` managed-key & launch contract tests |
| `launcher` JS suite (`npm test`) | **393 / 393 passed** | Includes Native NoMesh UI section tests |
| Invariance checks | **Passed** | `git diff` empty on `crates/larp-shader/`, `shaders/replace/`, root `Cargo.toml` (`0.1.0`), and `website/` |

---

## Known Limitations
- **Remaining Native D3D12 requirements still apply:** Native still requires Shader Model 6.6, Resource Binding Tier 3, Tiled Resources Tier 2, Enhanced Barriers, and Resizable BAR / `GPU_UPLOAD` heaps (or opted-in staging where supported). Older Pascal/RDNA 1 drivers that do not expose SM 6.6 or Enhanced Barriers will still be rejected truthfully by `Can::lacks()` and fall back to Classic.
- **Performance overhead vs hardware Mesh Shaders:** Emulating mesh shaders via `CS -> 64 MiB Scratch -> VS` adds compute bandwidth, scratch barriers, and expanded `max_primitives * 3` vertex invocations; intended strictly for GPUs without hardware Mesh Shaders or validation testing.
- **Live gameplay verification pending:** No game executable was launched during offline verification; live testing on RTX 3060 with `LARP_NATIVE_NOMESH=1` and on non-mesh GPUs is required before tagging `v1.3.5`.
