# Bundled mimalloc

Leek Build builds its allocator from this folder and `../mimalloc-0.1.52` because the published crates still carry mimalloc
3.3.2, which can crash a new thread (#4589).

| Folder | Source |
| --- | --- |
| `libmimalloc-sys-0.1.49` | [`libmimalloc-sys` 0.1.49](https://crates.io/crates/libmimalloc-sys/0.1.49) |
| `libmimalloc-sys-0.1.49/c_src/mimalloc/v3` | mimalloc [v3.3.2](https://github.com/microsoft/mimalloc/tree/v3.3.2), `30b2d9d8`, as published in that crate |
| `mimalloc-0.1.52` | [`mimalloc` 0.1.52](https://crates.io/crates/mimalloc/0.1.52) |

Both crates come from [mimalloc_rust](https://github.com/purpleprotocol/mimalloc_rust) `abcd2be6`.

## Changes

- `c_src/mimalloc/v3/src/init.c`: `mi_tld_free` and `MI_THREADID_INVALID` are taken from mimalloc
  [v3.4.0](https://github.com/microsoft/mimalloc/tree/v3.4.0), `c7c242e3`. They keep a new thread that reuses the first
  thread's id from getting its freed heap (microsoft/mimalloc#1287).
- `build.rs`: rebuilds when the C sources change.
- `../mimalloc-0.1.52/Cargo.toml`: uses this folder by path, and has no `readme` entry.
- Left out: the v2 sources, which no enabled feature uses, and files the build does not need (CI, CMake, `contrib`,
  the original READMEs and lockfiles).

## Removing it

Once the published crates carry mimalloc 3.4.0 or later, raise the version in the workspace, set
`mimalloc.workspace = true` in `apps/larp/Cargo.toml` and delete both folders. Keep
`apps/larp/tests/allocator_thread_reuse.rs`. Recheck the option ids in `apps/larp/src/main.rs`.

Editing the root `Cargo.toml` changes the shader translator's source digest, so the translation table has to be
verified again in the same change.
