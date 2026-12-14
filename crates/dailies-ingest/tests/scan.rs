//! P2-T1: the Pocket 4 Pro profile on the synthetic fake card (`tests/fixtures/fake-card`,
//! built by `scripts/make-fake-card.sh`) — grouping, `.Trashes`, orphan sidecars, junk and
//! system folders, unknown files — and detection by content.

use std::path::PathBuf;

use dailies_ingest::source::{self, DjiPocket4Pro, FileRole, SourceProfile};

fn fake_card() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-card")
}

#[test]
fn scans_the_fake_card_layout() {
    let card = fake_card();
    assert!(DjiPocket4Pro.detect(&card));
    assert!(source::detect(&card, false).is_some());
    let scan = DjiPocket4Pro.scan(&card).unwrap();
    let names: Vec<&str> = scan
        .clips
        .iter()
        .map(|c| c.original.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "DJI_20261124160000_0003_D.MP4",
            "DJI_20261125075231_0002_D.MP4",
            "DJI_20261125083101_0012_D.MP4",
            "DJI_20261125090000_0004_D.MP4",
            "DJI_20261125090100_0005_D.MP4",
        ],
        "the Mac-trashed 0001 is not a clip"
    );
    let c2 = &scan.clips[1];
    assert!(c2.sidecar(FileRole::Lrf).is_some());
    assert!(c2.sidecar(FileRole::Thm).is_some());
    assert!(c2.sidecar(FileRole::Scr).is_some());
    assert!(scan.clips[2].sidecar(FileRole::Aac).is_some());
    let mut loose: Vec<(FileRole, &str)> = scan
        .unclassified
        .iter()
        .map(|(r, f)| (*r, f.rel.as_str()))
        .collect();
    loose.sort();
    assert_eq!(
        loose,
        [
            (FileRole::Lrf, "DCIM/DJI_001/DJI_20261124154044_0001_D.LRF"),
            (FileRole::Other, "DCIM/DJI_001/DJI_20261125100000_0006.JPG"),
            (FileRole::Other, "DCIM/PANORAMA/100/PANO_0001.JPG"),
        ],
        "orphan LRF and unknown files are copied, not clips"
    );
    let ignored: Vec<&str> = scan.ignored.iter().map(|(p, _)| p.as_str()).collect();
    for want in [
        ".Trashes",
        ".fseventsd",
        "System Volume Information",
        "$RECYCLE.BIN",
        "DCIM/DJI_001/._DJI_20261125075231_0002_D.MP4",
        "MISC/PP-041.db",
        "MISC/IDX",
        "MISC/THM/DJI_001/DJI_20261124154044_0001_D.THM",
    ] {
        assert!(
            ignored.contains(&want),
            "{want} should be ignored: {ignored:?}"
        );
    }
    // Detection is by content: an empty volume or a non-DJI DCIM is not ours.
    let dir = tempfile::tempdir().unwrap();
    assert!(source::detect(dir.path(), false).is_none());
    std::fs::create_dir_all(dir.path().join("DCIM/100CANON")).unwrap();
    std::fs::write(dir.path().join("DCIM/100CANON/IMG_0001.JPG"), b"x").unwrap();
    assert!(source::detect(dir.path(), false).is_none());
    assert_eq!(
        source::detect(dir.path(), true).map(|p| p.id()),
        Some(source::GENERIC_DCIM),
        "only with the opt-in"
    );
}
