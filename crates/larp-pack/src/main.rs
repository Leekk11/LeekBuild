//! `make-pack <the game's folder, or a created-shaders.bin> <render.pack> [--check] [--against <a ready pack>] [--before <pack>] [--only <hash>[,<hash>..]] [--threads n] [--card <kind> | --amd | --other] [--no-rays]`: makes the pack from
//! the game's files or collected containers. `--check` has each program looked at by Microsoft's validator (of the Windows SDK), `--against` says what a
//! ready pack has and ours has not (it is only looked at for its list). `--before` takes over what did not change from a pack this made before; what
//! it was made with stands beside each (`<render.pack>.recipe`). `--only`: a pack of these programs alone, to look at them in no time; a mesh program has
//! its packed form there if its pixel program is with it.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use larp_shader::emit::validator::Validator;
use larp_pack::{Before, Card, check_memory, hash, make, of_game_selected, recipe, worker_limit};

/// The containers of Darner's file: `VICPSHD1`, then each behind its length.
fn collected(mut input: impl Read, only: Option<&BTreeSet<u64>>) -> io::Result<Vec<(u64, Vec<u8>)>> {
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic != b"VICPSHD1" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no file of collected programs"));
    }
    // An interrupted capture can end partway through the last record. Keep
    // complete records without ever holding a second copy of the capture.
    let mut out = BTreeMap::new();
    let mut next = |buf: &mut [u8]| match input.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    };
    let mut len = [0; 4];
    while next(&mut len)? {
        let size = u32::from_le_bytes(len) as usize;
        if size > 64 << 20 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a collected shader exceeds 64 MiB"));
        }
        check_memory()?;
        let mut bytes = vec![0; size];
        if !next(&mut bytes)? { break; }
        let key = hash(&bytes);
        if only.is_none_or(|hashes| hashes.contains(&key)) {
            out.entry(key).or_insert(bytes);
        }
    }
    Ok(out.into_iter().collect())
}

/// The standalone tool can be rerun with a different capture or --only set.
/// Pair selection depends on both stages being present, so those inputs must
/// agree before a previous pack or an interrupted journal can be reused.
fn input_stamp(containers: &[(u64, Vec<u8>)]) -> String {
    let mut hash = blake3::Hasher::new();
    for (key, _) in containers {
        hash.update(&key.to_le_bytes());
    }
    format!("inputs {}\n", hash.finalize().to_hex())
}

/// The programs of a pack that the renderer looks for: hash, stage, form.
fn listed(path: &str) -> Result<BTreeSet<(u64, u8, u8)>, String> {
    let of = |e: std::io::Error| format!("{path}: {e}");
    let mut file = std::fs::File::open(path).map_err(of)?;
    let mut head = [0; 16];
    file.read_exact(&mut head).map_err(of)?;
    let count = u32::from_le_bytes(head[8..12].try_into().expect("four")) as usize;
    if &head[..8] != b"HUSTLER2" || count > 1 << 16 {
        return Err(format!("{path}: invalid shader pack index"));
    }
    let mut list = vec![0; 56 * count];
    file.read_exact(&mut list).map_err(of)?;
    Ok(list.chunks_exact(56).map(|e| (u64::from_le_bytes(e[..8].try_into().expect("eight")), e[8], e[9]))
        .filter(|e| matches!(e.2, 0 | 2) || (e.2 == larp_pack::PACKED && e.1 != larp_pack::Stage::Compute as u8)).collect())
}

/// The validator of the Windows SDK: `dxil.dll`, or the compiler, which has had it inside since.
fn validator() -> Option<PathBuf> {
    Validator::default_path().or_else(|| {
        let kits = std::fs::read_dir(r"C:\Program Files (x86)\Windows Kits\10\bin").ok()?;
        kits.flatten().map(|v| v.path().join(r"x64\dxcompiler.dll")).filter(|p| p.is_file()).max()
    })
}

fn run() -> Result<(), String> {
    let (mut files, mut check, mut against, mut before, mut only, mut threads) = (Vec::new(), false, None, None, None, std::thread::available_parallelism().map_or(4, |n| n.get()));
    let mut card = Card { nvidia: true, lanes: 32, half: true, ..Card::default() };
    let mut no_rays = false;
    let mut arguments = std::env::args().skip(1);
    while let Some(a) = arguments.next() {
        match a.as_str() {
            "--check" => check = true,
            "--against" => against = arguments.next(),
            "--before" => before = arguments.next(),
            "--only" => {
                let hashes = arguments.next().unwrap_or_default();
                let read = hashes.split(',').map(|h| u64::from_str_radix(h, 16)).collect::<Result<BTreeSet<_>, _>>();
                only = Some(read.map_err(|e| format!("--only wants the hashes of programs with commas between them: {e}"))?);
            }
            "--threads" => threads = arguments.next().and_then(|n| n.parse().ok()).ok_or("--threads wants a number")?,
            "--card" => card = arguments.next().and_then(|n| n.parse().ok()).ok_or("--card wants a word like nvidia-32+half (leek_build native-card says this PC's)")?,
            "--amd" => card = Card { amd: true, lanes: 64, half: true, ..Card::default() },
            "--other" => card = Card { lanes: 32, half: true, ..Card::default() },
            "--no-rays" => no_rays = true,
            _ => files.push(a),
        }
    }
    card.no_rays |= no_rays;
    let [from, to] = &files[..] else { return Err("make-pack <game folder or created-shaders.bin> <render.pack> [--check] [--against <pack>] [--before <pack>] [--only <hash>[,<hash>..]] [--threads n] [--card <kind> | --amd | --other] [--no-rays]".to_owned()) };
    let of = |e: std::io::Error| format!("{from}: {e}");
    let containers = if std::path::Path::new(from).is_dir() {
        of_game_selected(from.as_ref(), threads, only.as_ref()).map_err(of)?
    } else {
        collected(io::BufReader::new(std::fs::File::open(from).map_err(of)?), only.as_ref()).map_err(of)?
    };
    let threads = worker_limit(threads);
    // (One each: a validator takes one program at a time.)
    let validators: Vec<Mutex<Validator>> = if check { (0..threads).map(|_| Validator::load(validator().as_deref()).map(Mutex::new)).collect::<Result<_, _>>()? } else { Vec::new() };
    let turn = AtomicUsize::new(0);
    let refused = Mutex::new(Vec::new());
    std::panic::set_hook(Box::new(|_| {}));
    let began = Instant::now();
    let stamp = input_stamp(&containers);
    let current = format!("{stamp}{}", recipe(card));
    let key = blake3::hash(current.as_bytes()).to_hex();
    let out = std::path::Path::new(to);
    let scratch = PathBuf::from(format!("{to}.work"));
    let work = scratch.join(&key[..16]);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let said = std::cell::Cell::new(0);
    let beside = |pack: &str| format!("{pack}.recipe");
    let told = before.as_deref().map(|pack| std::fs::read_to_string(beside(pack)).map_err(|e| format!("{}: {e}", beside(pack)))).transpose()?;
    let went = make(
        &containers,
        card,
        &work,
        out,
        threads,
        before.as_deref().zip(told.as_deref()).and_then(|(pack, old)| Some(Before { pack: pack.as_ref(), recipe: old.strip_prefix(&stamp)? })),
        &|m| {
            if check {
                let v = &validators[turn.fetch_add(1, Relaxed) % validators.len()];
                // (A copy: the validator writes its own digest into what it is shown.)
                if let Err(why) = v.lock().unwrap_or_else(|e| e.into_inner()).validate(&mut m.code.clone()) {
                    refused.lock().unwrap_or_else(|e| e.into_inner()).push((m.hash, m.stage, why));
                }
            }
            Ok(())
        },
        &|done, all| {
            if 10 * done / all.max(1) > said.replace(10 * done / all.max(1)) {
                eprintln!("{done} of {all}, {:.0} s", began.elapsed().as_secs_f64());
            }
        },
    )?;
    std::fs::write(beside(to), current).map_err(|e| format!("{}: {e}", beside(to)))?;
    let _ = std::fs::remove_file(work.join(format!("list-{card}")));
    let _ = std::fs::remove_dir(&work);
    let _ = std::fs::remove_dir(&scratch);
    println!("{} containers in {:.0} s: quad {}, vertex {}, pixel {}, compute {}, mesh {} made ({} ours), {} joined, {} packed, {} raw reflections, {} raw shadows, {} of the game's beside ours, {} of ours beside the game's, {} kept from before", containers.len(), began.elapsed().as_secs_f64(), went.made[0], went.made[1], went.made[2], went.made[3], went.made[4], went.ours, went.joined, went.packed, went.reflections, went.raw, went.titles, went.native, went.kept);
    went.notes.iter().for_each(|(hash, note)| println!("  {hash:016x}: {note}"));
    let mut why: BTreeMap<&str, usize> = BTreeMap::new();
    went.missing.iter().for_each(|m| *why.entry(&m.why).or_default() += 1);
    let list: String = went.missing.iter().map(|m| format!("{:016x} {}: {}\n", m.hash, m.stage.map_or("no stage".to_owned(), |s| format!("{s:?}")), m.why)).collect();
    let beside = format!("{to}.missing.txt");
    std::fs::write(&beside, list).map_err(|e| format!("{beside}: {e}"))?;
    println!("{} not made ({beside})", went.missing.len());
    why.iter().for_each(|(why, n)| println!("  {n}: {why}"));
    let refused = refused.into_inner().unwrap_or_else(|e| e.into_inner());
    if check {
        println!("{} refused by the validator", refused.len());
        let mut kinds: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (hash, stage, why) in &refused {
            let first = why.lines().find(|l| l.contains("error")).or(why.lines().next()).unwrap_or_default();
            let class: String = first.chars().filter(|c| !c.is_ascii_digit()).take(150).collect();
            kinds.entry(class).or_insert_with(|| (0, format!("{hash:016x} {stage:?}: {first}"))).0 += 1;
        }
        kinds.values().for_each(|(n, one)| println!("  {n}: such as {one}"));
    }
    if let Some(ready) = against {
        let (ready, made) = (listed(&ready)?, listed(to)?);
        let lacks: Vec<_> = ready.difference(&made).collect();
        println!("the ready pack has {}, ours {}; {} of the ready one's are not in ours, {} of ours not in the ready one", ready.len(), made.len(), lacks.len(), made.difference(&ready).count());
        for form in [0, 2, 3] {
            println!("  form {form}: {:?}", (0..5).map(|s| lacks.iter().filter(|l| l.1 == s && l.2 == form).count()).collect::<Vec<_>>());
        }
        lacks.iter().filter(|l| l.2 == 0).take(40).for_each(|l| println!("  {:016x} stage {}", l.0, l.1));
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_are_streamed_and_only_complete_selected_records_are_kept() {
        let mut capture = b"VICPSHD1".to_vec();
        for bytes in [b"mesh", b"draw", b"mesh"] {
            capture.extend(4u32.to_le_bytes());
            capture.extend(bytes);
        }
        capture.extend(4u32.to_le_bytes());
        capture.extend(b"cu");
        let all = collected(&capture[..], None).unwrap();
        let selected = collected(&capture[..], Some(&BTreeSet::from([hash(b"mesh")]))).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(selected, [(hash(b"mesh"), b"mesh".to_vec())]);
        assert_ne!(input_stamp(&all), input_stamp(&selected));
        let mut bad = b"VICPSHD1".to_vec();
        bad.extend(u32::MAX.to_le_bytes());
        assert_eq!(collected(&bad[..], None).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
