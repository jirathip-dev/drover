use super::fixtures::{len32, pet_zip, png, zip, ZipFile};
use super::inflate::inflate;
use super::{broken_pets, pet_site_download, Kind, PetError, PetSource, Stored, BUILT_IN, MAX_PET_FILE_BYTES};
use crate::config::Config;
use crate::host::fetch::FetchError;
use crate::scratch::ScratchDir;
use crate::DroverService;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const FOX: &str = r#"{"id": "fox", "displayName": " Fox\u0007 ", "spritesheetPath": "sheet.png"}"#;
const FIXED: &str = "cbc82f2a4e55c8409000";
const ZEROS_100_000: &str = "edc13101000000c2a0f54f6d0d0fa0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000805703";
const FOX_ID: &str = "ab56ca4c51b252504acbaf50aa0500";
const EMPTY_FIXED: [u8; 5] = [2, 8, 32, 128, 0];
const EMPTY_DYNAMIC: &str = "04c0810800000000207feb43001c880000000000f2b73e";
const DYNAMIC: &str = "a590c90d04210c0413aac7d80603f927b60529ac8410479ffe080687687252cd38f46007450ec6622549059d1c11c5fa88641647b45c053c0fe6c7a627b9d89b39c864aba6d42482ddb48c4d25219253ecc93a2cf77aeb5d7df4ab2f48a8046992e30929a7a8d21a68a39996fb9a1be1068917aa6f40631ad6c806ef57226f1d4b59ad6e49ab5ab85e7947709c45f0fd37931f";

fn riff(chunks: &[(&[u8], &[u8])]) -> Vec<u8> {
    let body: Vec<u8> = chunks
        .iter()
        .flat_map(|(kind, data)| [kind, &len32(data)[..], data, &[0][..data.len() % 2]].concat())
        .collect();
    let body = [b"WEBP", &body[..]].concat();
    [b"RIFF", &len32(&body)[..], &body].concat()
}

fn lossless(width: u32, height: u32) -> Vec<u8> {
    [&[0x2f][..], &((width - 1) | ((height - 1) << 14)).to_le_bytes()].concat()
}

fn open(home: &Path) -> Result<DroverService> {
    DroverService::open(Config {
        state_db: home.join("drover.db"),
        ..Config::default()
    })
}

fn home() -> Result<(ScratchDir, DroverService)> {
    let home = ScratchDir::new("pets")?;
    let svc = open(&home)?;
    Ok((home, svc))
}

fn fox() -> Vec<u8> {
    pet_zip(FOX, "sheet.png", &png(1536, 1872, &[]))
}

fn place(home: &Path, id: &str, picture: &[u8]) -> Result<PathBuf> {
    let folder = home.join("pets").join(id);
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("pet.json"), format!(r#"{{"displayName": "The {id}"}}"#))?;
    std::fs::write(folder.join("own.png"), picture)?;
    Ok(folder)
}

fn hex(text: &str) -> Result<Vec<u8>> {
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
        .collect()
}

fn ids(svc: &DroverService) -> Result<Vec<String>> {
    Ok(svc.pets()?.pets.into_iter().map(|pet| pet.id).collect())
}

fn uses(svc: &DroverService, agent: &str) -> Result<Option<String>> {
    Ok(svc.pets()?.agents.remove(agent))
}

#[test]
fn both_sizes_of_png_and_webp_are_accepted() -> Result<()> {
    let (home, svc) = home()?;
    let canvas = |rows: u8| [0, 0, 0, 0, 0xff, 5, 0, rows, 7, 0];
    let mut lossy = b"\0\0\0\x9d\x01\x2a".to_vec();
    lossy.extend([0, 6, 0x50, 7]);
    let pictures = [
        ("a", "p.png", png(1536, 1872, &[(b"tEXt", b"note")]), 9),
        ("b", "p.PNG", png(1536, 2288, &[]), 11),
        ("c", "p.webp", riff(&[(b"VP8L", &lossless(1536, 1872))]), 9),
        ("d", "p.webp", riff(&[(b"VP8L", &lossless(1536, 2288))]), 11),
        ("e", "p.webp", riff(&[(b"VP8 ", &lossy)]), 9),
        (
            "f",
            "p.webp",
            riff(&[(b"VP8X", &canvas(0x4f)), (b"ICCP", b"icc"), (b"VP8 ", &lossy)]),
            9,
        ),
    ];
    for (id, file, picture, rows) in &pictures {
        let added = svc.add_pet(PetSource::Zip(pet_zip(&format!(r#"{{"id": "{id}"}}"#), file, picture)))?;
        assert_eq!((added.id.as_str(), added.name.as_str(), added.rows), (*id, *id, *rows));
        let sheet = svc.pet_sheet(id)?;
        assert_eq!(sheet.bytes.as_ref(), picture.as_slice());
        assert_eq!(added.sheet, format!("/api/v1/pets/{id}/sheet?v={}", sheet.version));
    }
    assert_eq!(broken_pets(&home.join("pets")), []);
    Ok(())
}

#[test]
fn a_picture_of_the_wrong_size_or_type_is_refused() -> Result<()> {
    let good = png(1536, 1872, &[]);
    let still = lossless(1536, 1872);
    let animated = [2, 0, 0, 0, 0xff, 5, 0, 0x4f, 7, 0];
    let mut cut = good.clone();
    cut.truncate(good.len() - 1);
    let mut flipped = good.clone();
    flipped[20] ^= 1;
    for (label, file, picture) in [
        ("three rows", "p.png", png(1536, 624, &[])),
        ("too wide", "p.png", png(3072, 1872, &[])),
        ("small webp", "p.webp", riff(&[(b"VP8L", &lossless(192, 208))])),
        ("webp named png", "p.png", riff(&[(b"VP8L", &still)])),
        ("png named webp", "p.webp", good.clone()),
        ("html named png", "p.png", b"<script>alert(1)</script>".to_vec()),
        ("cut short", "p.png", cut),
        ("bad checksum", "p.png", flipped),
        ("data after the end", "p.png", [&good[..], b"more"].concat()),
        ("animated png", "p.png", png(1536, 1872, &[(b"acTL", &[0; 8])])),
        (
            "animated webp",
            "p.webp",
            riff(&[(b"VP8X", &animated), (b"VP8L", &still)]),
        ),
        ("two frames", "p.webp", riff(&[(b"VP8L", &still), (b"VP8L", &still)])),
        (
            "extra webp data",
            "p.webp",
            [riff(&[(b"VP8L", &still)]), b"more".to_vec()].concat(),
        ),
    ] {
        refused(label, pet_zip(r#"{"id": "fox"}"#, file, &picture))?;
    }
    Ok(())
}

fn refused(label: &str, bytes: Vec<u8>) -> Result<String> {
    let (home, svc) = home()?;
    let outcome = svc.add_pet(PetSource::Zip(bytes));
    let Err(PetError::Refused(why)) = outcome else {
        return Err(anyhow!("{label} was not refused: {outcome:?}"));
    };
    assert_eq!(ids(&svc)?, ["horse", "sheepdog", "drop", "bunny"], "{label}");
    assert!(!home.join("pets").exists(), "{label} left files behind");
    Ok(why)
}

#[test]
fn a_zip_with_anything_but_the_two_files_is_refused() -> Result<()> {
    let picture = png(1536, 1872, &[]);
    let json = || ZipFile::stored("pet.json", br#"{"id": "fox"}"#);
    let sheet = |name| ZipFile::stored(name, &picture);
    let extra = |name| zip(&[json(), sheet("p.png"), ZipFile::stored(name, b"x")]);
    let link = ZipFile {
        unix_mode: 0o120_777,
        ..sheet("p.png")
    };
    let mut renamed = zip(&[json(), sheet("p.png")]);
    let local = renamed
        .windows(5)
        .position(|w| w == b"p.png")
        .ok_or_else(|| anyhow!("no name"))?;
    renamed[local] = b'q';
    for (label, bytes) in [
        ("script", extra("run.sh")),
        ("second picture", extra("other.png")),
        ("folder", extra("folder/")),
        ("no picture", zip(&[json()])),
        ("no manifest", zip(&[sheet("a.png"), sheet("b.png")])),
        ("two manifests", zip(&[json(), json()])),
        ("svg", zip(&[json(), sheet("p.svg")])),
        ("parent path", zip(&[json(), sheet("../p.png")])),
        ("nested path", zip(&[json(), sheet("a/p.png")])),
        ("absolute path", zip(&[json(), sheet("/p.png")])),
        ("windows path", zip(&[json(), sheet("..\\p.png")])),
        ("hidden file", zip(&[json(), sheet(".p.png")])),
        ("symlink", zip(&[json(), link])),
        ("two names for one file", renamed),
        ("not a zip", b"hello".to_vec()),
        ("empty", Vec::new()),
    ] {
        refused(label, bytes)?;
    }
    let good = fox();
    for end in 0..good.len() {
        assert!(Stored::from_zip(&good[..end]).is_err(), "cut at {end}");
    }
    Ok(())
}

#[test]
fn the_id_cannot_leave_the_pets_folder() -> Result<()> {
    let picture = png(1536, 1872, &[]);
    let long = "x".repeat(65);
    for id in [
        "../fox",
        "..",
        ".",
        "",
        "a/b",
        "Fox",
        "fox.",
        ".incoming",
        "agents",
        &long,
    ] {
        refused(id, pet_zip(&format!(r#"{{"id": "{id}"}}"#), "p.png", &picture))?;
    }
    for manifest in [
        "{}",
        "[]",
        "not json",
        r#"{"id": 7}"#,
        r#"{"id": "fox", "spritesheetPath": "../p.png"}"#,
    ] {
        refused(manifest, pet_zip(manifest, "p.png", &picture))?;
    }
    Ok(())
}

#[test]
fn oversized_files_and_zip_bombs_are_refused() -> Result<()> {
    let too_long = MAX_PET_FILE_BYTES + 1;
    let zeros = hex(ZEROS_100_000)?;
    assert_eq!(inflate(&zeros, 100_000), Some(vec![0; 100_000]));
    let bomb = |size: usize| -> Result<Vec<u8>> {
        let picture = ZipFile {
            method: 8,
            size: u32::try_from(size)?,
            ..ZipFile::stored("p.png", &zeros)
        };
        Ok(zip(&[ZipFile::stored("pet.json", br#"{"id": "fox"}"#), picture]))
    };
    let why = refused("declared bomb", bomb(too_long)?)?;
    assert!(why.contains("larger than"), "{why}");
    refused("undeclared bomb", bomb(100)?)?;
    let empty_blocks = EMPTY_FIXED.repeat(3_000_000);
    let picture = ZipFile {
        method: 8,
        size: u32::try_from(MAX_PET_FILE_BYTES)?,
        ..ZipFile::stored("p.png", &empty_blocks)
    };
    let json = ZipFile::stored("pet.json", br#"{"id": "fox"}"#);
    refused("empty blocks", zip(&[json, picture]))?;
    refused(
        "huge manifest",
        pet_zip(&" ".repeat(70_000), "p.png", &png(1536, 1872, &[])),
    )?;
    refused("huge upload", vec![0; too_long])?;
    Ok(())
}

#[test]
fn inflate_reads_both_huffman_forms_and_stops_at_the_size() -> Result<()> {
    let squares: String = (0..120).map(|i| format!("{},", i * i % 97)).collect();
    let (fixed, dynamic) = (hex(FIXED)?, hex(DYNAMIC)?);
    assert_eq!(inflate(&fixed, 17).as_deref(), Some(&b"horse horse horse"[..]));
    assert_eq!(inflate(&dynamic, squares.len()).as_deref(), Some(squares.as_bytes()));
    assert_eq!(inflate(b"\x01\x02\0\xfd\xffhi", 2).as_deref(), Some(&b"hi"[..]));
    assert_eq!(inflate(&dynamic, squares.len() - 1), None);
    assert_eq!(inflate(&fixed, 16), None);
    assert_eq!(inflate(&[&fixed[..], b"x"].concat(), 17), None);
    assert_eq!(inflate(b"\x07", 10), None);
    for end in 0..dynamic.len() {
        assert_eq!(inflate(&dynamic[..end], squares.len()), None, "{end}");
    }
    Ok(())
}

#[test]
fn inflate_stops_after_too_many_blocks_that_add_nothing() -> Result<()> {
    let end = [3, 0];
    for empty in [&EMPTY_FIXED[..], &hex(EMPTY_DYNAMIC)?, b"\0\0\0\xff\xff"] {
        let blocks = |times| [&empty.repeat(times)[..], &end].concat();
        assert_eq!(inflate(&blocks(200), 0), Some(Vec::new()), "{empty:?}");
        assert_eq!(inflate(&blocks(1024), 0), None, "{empty:?}");
    }
    Ok(())
}

#[test]
fn a_missing_default_pet_is_replaced_by_the_horse() -> Result<()> {
    let (home, svc) = home()?;
    assert_eq!(svc.pets()?.default, "horse");
    for (agent, pet) in [("claude", "horse"), ("codex", "horse"), ("antigravity", "drop")] {
        assert_eq!(uses(&svc, agent)?.as_deref(), Some(pet), "{agent}");
    }
    place(&home, "clawd", &png(1536, 1872, &[]))?;
    place(&home, "codex", &png(1536, 2288, &[]))?;
    for (agent, pet) in [("claude", "clawd"), ("codex", "codex"), ("antigravity", "drop")] {
        assert_eq!(uses(&svc, agent)?.as_deref(), Some(pet), "{agent}");
    }
    Ok(())
}

#[test]
fn choices_and_pets_survive_a_restart() -> Result<()> {
    let (home, svc) = home()?;
    let added = svc.add_pet(PetSource::Zip(fox()))?;
    assert_eq!((added.name.as_str(), added.rows), ("Fox", 9));
    svc.choose_pet("claude", "fox")?;
    svc.choose_pet("Antigravity-ACP", "bunny")?;
    svc.choose_pet("grok", "sheepdog")?;
    let before = svc.pets()?;
    drop(svc);
    let svc = open(&home)?;
    assert_eq!(svc.pets()?, before);
    for (agent, pet) in [("claude", "fox"), ("antigravity", "bunny"), ("grok", "sheepdog")] {
        assert_eq!(uses(&svc, agent)?.as_deref(), Some(pet), "{agent}");
    }
    assert!(matches!(svc.choose_pet("claude", "wolf"), Err(PetError::Missing(_))));
    assert!(matches!(svc.choose_pet("../x", "horse"), Err(PetError::Refused(_))));
    Ok(())
}

#[test]
fn removing_a_pet_in_use_returns_its_agents_to_their_default() -> Result<()> {
    let (home, svc) = home()?;
    svc.add_pet(PetSource::Zip(fox()))?;
    for agent in ["claude", "antigravity", "grok"] {
        svc.choose_pet(agent, "fox")?;
    }
    let left = svc.remove_pet("fox")?;
    assert_eq!(left.agents.get("claude").map(String::as_str), Some("horse"));
    assert_eq!(left.agents.get("antigravity").map(String::as_str), Some("drop"));
    assert!(!left.agents.contains_key("grok"));
    assert_eq!(std::fs::read_dir(home.join("pets"))?.count(), 0);

    svc.add_pet(PetSource::Zip(fox()))?;
    assert_eq!(
        uses(&svc, "claude")?.as_deref(),
        Some("horse"),
        "an old choice came back"
    );
    assert!(matches!(svc.remove_pet("horse"), Err(PetError::Conflict(_))));
    for id in ["wolf", "..", "../pets/fox", ".incoming"] {
        assert!(matches!(svc.remove_pet(id), Err(PetError::Missing(_))), "{id}");
    }
    assert!(home.join("pets/fox/pet.json").exists());
    Ok(())
}

#[test]
fn an_added_pet_never_replaces_another() -> Result<()> {
    let (home, svc) = home()?;
    let own = png(1536, 2288, &[]);
    place(&home, "fox", &own)?;
    let horse = pet_zip(r#"{"id": "horse"}"#, "p.png", &png(1536, 1872, &[]));
    for bytes in [fox(), horse] {
        assert!(matches!(svc.add_pet(PetSource::Zip(bytes)), Err(PetError::Conflict(_))));
    }
    assert_eq!(svc.pet_sheet("fox")?.bytes.as_ref(), own.as_slice());
    Ok(())
}

#[test]
fn a_placed_pet_shows_its_new_picture_and_a_broken_one_is_reported() -> Result<()> {
    let (home, svc) = home()?;
    let folder = place(&home, "clawd", &png(1536, 1872, &[]))?;
    let sheet = |svc: &DroverService| -> Result<Option<String>> {
        Ok(svc.pets()?.pets.into_iter().find(|p| p.id == "clawd").map(|p| p.sheet))
    };
    let before = sheet(&svc)?;
    std::fs::write(folder.join("own.png"), png(1536, 1872, &[(b"tEXt", b"new")]))?;
    let after = sheet(&svc)?;
    assert!(
        before.is_some() && after.is_some() && before != after,
        "{before:?} {after:?}"
    );

    let pets = home.join("pets");
    place(&home, "short", &png(1536, 624, &[]))?;
    place(&home, "agents", &png(1536, 1872, &[]))?;
    std::fs::write(pets.join("loose.png"), b"x")?;
    let secret = home.join("secret.png");
    std::fs::write(&secret, png(1536, 1872, &[]))?;
    let linked = place(&home, "linked", b"")?;
    std::fs::remove_file(linked.join("own.png"))?;
    std::os::unix::fs::symlink(&secret, linked.join("own.png"))?;
    let broken: Vec<String> = broken_pets(&pets).into_iter().map(|(name, _)| name).collect();
    assert_eq!(broken, ["agents", "linked", "loose.png", "short"]);
    assert_eq!(ids(&svc)?.last().map(String::as_str), Some("clawd"));
    let rows = crate::doctor::pet_checks(&pets);
    assert!(rows
        .iter()
        .any(|c| c.name == "pet short" && c.detail.contains("1536 x 624")));
    Ok(())
}

#[test]
fn a_link_is_downloaded_once_and_pet_pages_resolve_to_their_zip() -> Result<()> {
    let (_home, svc) = home()?;
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&asked);
    let svc = svc.with_pet_downloads(Arc::new(move |link| {
        log.lock()
            .map_err(|e| FetchError::Failed(e.to_string()))?
            .push(link.to_string());
        Ok(fox())
    }));
    svc.add_pet(PetSource::Link(" https://codex-pets.net/#/pets/fox ".into()))?;
    svc.pets()?;
    svc.pet_sheet("fox")?;
    let asked = asked.lock().map_err(|e| anyhow!("{e}"))?;
    assert_eq!(*asked, ["https://codex-pets.net/api/pets/fox/download"]);

    let zip = Some("https://codex-pets.net/api/pets/a-1/download");
    for page in [
        "https://codex-pets.net/share/a-1",
        "HTTPS://www.Codex-Pets.net/#/pets/a-1?comment=2",
    ] {
        assert_eq!(pet_site_download(page).as_deref(), zip, "{page}");
    }
    for other in [
        "https://codex-pets.net/api/pets/a-1/download",
        "https://codex-pets.net.example.com/share/a-1",
        "https://example.com/#/pets/a-1",
        "https://codex-pets.net/share/../x",
        "https://codex-pets.net/#/collections/a",
    ] {
        assert_eq!(pet_site_download(other), None, "{other}");
    }
    Ok(())
}

#[test]
fn the_real_downloader_refuses_this_machine() -> Result<()> {
    let (home, svc) = home()?;
    for link in [
        "http://127.0.0.1:9/a.zip",
        "http://10.0.0.1/a.zip",
        "http://100.100.100.100/a.zip",
    ] {
        let outcome = svc.add_pet(PetSource::Link(link.into()));
        assert!(matches!(outcome, Err(PetError::Refused(_))), "{link}: {outcome:?}");
    }
    assert!(!home.join("pets").exists());
    Ok(())
}

#[test]
fn only_our_own_pets_are_built_in_and_each_has_every_row() -> Result<()> {
    let names: Vec<&str> = BUILT_IN.iter().map(|pet| pet.name.as_str()).collect();
    assert_eq!(names, ["Horse", "Sheepdog", "Drop", "Bunny"]);
    for pet in BUILT_IN.iter() {
        assert_eq!(
            super::picture::rows(&pet.bytes, Kind::Png).map_err(|e| anyhow!(e))?,
            pet.rows
        );
    }
    Ok(())
}

#[test]
fn a_compressed_file_is_unpacked_and_its_checksum_is_checked() -> Result<()> {
    let (_home, svc) = home()?;
    let packed = hex(FOX_ID)?;
    let plain = ZipFile::stored("pet.json", br#"{"id": "fox"}"#);
    let json = |crc| ZipFile {
        method: 8,
        size: plain.size,
        crc,
        ..ZipFile::stored("pet.json", &packed)
    };
    let picture = png(1536, 1872, &[]);
    let pack = |crc| zip(&[json(crc), ZipFile::stored("p.png", &picture)]);
    refused("wrong checksum", pack(plain.crc ^ 1))?;
    assert_eq!(svc.add_pet(PetSource::Zip(pack(plain.crc)))?.id, "fox");
    Ok(())
}
