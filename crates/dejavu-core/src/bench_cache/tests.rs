use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-bench-cache-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// FIPS 180-2 vectors, plus a million `a`s fed in uneven chunks across block boundaries.
#[test]
fn sha256_matches_the_standard_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    let mut h = Sha256::new();
    let a = vec![b'a'; 1_000_000];
    let mut rest = &a[..];
    for n in [1usize, 63, 64, 65, 127, 4096].iter().cycle() {
        if rest.is_empty() {
            break;
        }
        let k = (*n).min(rest.len());
        h.update(&rest[..k]);
        rest = &rest[k..];
    }
    assert_eq!(
        hex(&h.finish()),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn file_hash_follows_the_bytes() {
    let d = temp_dir("file");
    let (a, b) = (d.join("a.mp4"), d.join("b.mp4"));
    let mut bytes = vec![7u8; 300_000];
    std::fs::write(&a, &bytes).unwrap();
    bytes[123_456] ^= 1;
    std::fs::write(&b, &bytes).unwrap();
    let ha = file_sha256(&a).unwrap();
    assert_eq!(ha, sha256_hex(&std::fs::read(&a).unwrap()));
    assert_ne!(ha, file_sha256(&b).unwrap());
    assert!(file_sha256(&d.join("missing.mp4")).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

fn key() -> CacheKey {
    CacheKey::new("shrinkstat")
        .with("input_sha256", "aa")
        .with("binary_sha256", "bb")
        .with("threads", 8)
}

#[test]
fn same_key_hits_and_any_changed_part_misses() {
    let d = temp_dir("hit");
    let cache = BenchCache::new(&d);
    assert_eq!(cache.get(&key()), None, "empty cache");
    cache.put(&key(), "row,1").unwrap();
    assert_eq!(cache.get(&key()).as_deref(), Some("row,1"));
    // Insertion order does not matter, values and names do.
    let reordered = CacheKey::new("shrinkstat")
        .with("threads", 8)
        .with("binary_sha256", "bb")
        .with("input_sha256", "aa");
    assert_eq!(cache.get(&reordered).as_deref(), Some("row,1"));
    for changed in [
        key().with("threads", 9),
        key().with("input_sha256", "ab"),
        key().with("binary_sha256", "bc"),
        key().with("extra", "x"),
        CacheKey {
            kind: "sinkrec".into(),
            ..key()
        },
    ] {
        assert_ne!(changed.digest(), key().digest());
        assert_eq!(cache.get(&changed), None, "{changed:?}");
    }
    // A later put replaces the result.
    cache.put(&key(), "row,2").unwrap();
    assert_eq!(cache.get(&key()).as_deref(), Some("row,2"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn files_sit_in_the_cache_dir_and_a_bad_file_is_a_miss() {
    let d = temp_dir("bad");
    let cache = BenchCache::new(d.join("bench-cache"));
    cache.put(&key(), "row").unwrap();
    let p = cache.path_of(&key());
    assert_eq!(p.parent(), Some(d.join("bench-cache").as_path()));
    assert!(
        p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("shrinkstat-")
    );
    assert_eq!(p.extension().unwrap(), "json");
    // A file whose stored key differs (a collision or a hand edit) never hits.
    let mut other = std::fs::read_to_string(&p).unwrap();
    other = other.replace("\"bb\"", "\"zz\"");
    std::fs::write(&p, other).unwrap();
    assert_eq!(cache.get(&key()), None);
    std::fs::write(&p, "not json").unwrap();
    assert_eq!(cache.get(&key()), None);
    let leftovers: Vec<_> = std::fs::read_dir(d.join("bench-cache"))
        .unwrap()
        .flatten()
        .filter(|e| e.path() != p)
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&d);
}
