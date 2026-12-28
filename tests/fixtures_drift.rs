//! The shared fixtures this repo holds are the bytes their ONE owner has, and the files it owns are what the other repos copied. `fixtures.lock.json`
//! names each and the sha256 it must have; therawallet's `scripts/fixture-locks.ts` GENERATES it from the fixture registry, so no list is kept
//! here and no other repo has to be checked out. Whether the lock is current is the registry's own check (`npm run check-fixtures` in therawallet).

use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

const FIX: &str = "Never edit a copy: change its owner, run `npm run gen-fixtures` in therawallet and commit every repo it changed";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn json(path: &str) -> serde_json::Value {
    let bytes = fs::read(root().join(path)).unwrap_or_else(|e| panic!("{path} is missing ({e}). {FIX}"));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{path} is not JSON ({e}). {FIX}"))
}

#[test]
fn every_shared_file_is_the_bytes_its_owner_has() {
    let lock = json("fixtures.lock.json");
    let rows = |k: &str| lock[k].as_array().unwrap_or_else(|| panic!("fixtures.lock.json has no {k}")).clone();
    let (copies, owns) = (rows("copies"), rows("owns"));
    assert!(copies.len() >= 5 && !owns.is_empty(), "fixtures.lock.json names {} copies and {} owned files: an emptied lock checks nothing. {FIX}", copies.len(), owns.len());
    let wrong: Vec<String> = copies
        .iter()
        .chain(&owns)
        .filter_map(|r| {
            let path = r["path"].as_str().expect("path");
            let have = fs::read(root().join(path)).map(|b| hex::encode(Sha256::digest(b)));
            (have.ok().as_deref() != r["sha256"].as_str()).then(|| format!("{path} (owner: {})", r["owner"].as_str().unwrap_or("this repo; its copies are behind")))
        })
        .collect();
    assert!(wrong.is_empty(), "missing, or not the bytes the owner has: {}. {FIX}", wrong.join(", "));
}

/// `0x` and 24 to 40 hex digits, the shapes a seed address or prefix has in a shell script.
fn addresses(text: &str) -> Vec<String> {
    text.match_indices("0x")
        .map(|(i, _)| text[i + 2..].chars().take_while(char::is_ascii_hexdigit).take(40).collect::<String>())
        .filter(|h| h.len() >= 24)
        .map(|h| format!("0x{}", h.to_lowercase()))
        .collect()
}

/// The indexer hides seed accounts from every people list by ONE list (its priv/seed_markers.json; the copy here is held to it above). A script
/// that seeds an address the list does not hold would put fake people in front of users.
#[test]
fn no_seed_script_names_an_address_the_seed_list_does_not_hold() {
    let doc = json("scripts/seed-markers.json");
    let markers: Vec<(bool, &str)> = doc["markers"].as_array().expect("markers").iter().map(|m| (m["kind"] == "prefix", m["value"].as_str().expect("value"))).collect();
    let listed = |a: &str| markers.iter().any(|(prefix, v)| if *prefix { a.starts_with(v) } else { a == *v });

    let mut scripts: Vec<PathBuf> = fs::read_dir(root().join("scripts")).expect("scripts/").map(|e| e.expect("entry").path()).collect();
    scripts.retain(|p| p.extension().is_some_and(|x| x == "sh") && p.file_stem().is_some_and(|n| ["bench", "seed"].iter().any(|w| n.to_string_lossy().contains(w))));
    assert!(scripts.iter().any(|p| p.ends_with("bench-feed.sh")), "bench-feed.sh not found");
    for script in &scripts {
        let text = fs::read_to_string(script).expect("a readable script");
        assert!(text.contains("seed-markers.json"), "{} seeds without checking the seed list first", script.display());
        for a in addresses(&text) {
            assert!(listed(&a), "{} uses {a}, which scripts/seed-markers.json does not list: add it to theragraph-indexer priv/seed_markers.json. {FIX}", script.display());
        }
    }
}
