//! The fixture library of the UI tests: the import makes one stack and one burst set, and the grid query gives one
//! cell for each item.

use std::path::PathBuf;

use vernicia_core::db::Db;
use vernicia_core::grid;
use vernicia_testkit::library::{Shot, make};

#[test]
fn the_fixture_library_has_a_stack_and_a_burst() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fixture-library");
    let _ = std::fs::remove_dir_all(&root);
    let day = 19_860 * 86_400;
    let shots = [
        Shot {
            name: "a.jpg",
            capture: day + 100,
            seed: 0,
            burst: None,
        },
        Shot {
            name: "d.jpg",
            capture: day + 200,
            seed: 1,
            burst: None,
        },
        Shot {
            name: "d_modified.jpg",
            capture: day + 200,
            seed: 1,
            burst: None,
        },
        Shot {
            name: "b1.jpg",
            capture: day + 300,
            seed: 0,
            burst: Some("FIX-1"),
        },
        Shot {
            name: "b2.jpg",
            capture: day + 301,
            seed: 1,
            burst: Some("FIX-1"),
        },
        Shot {
            name: "b3.jpg",
            capture: day + 302,
            seed: 1,
            burst: Some("FIX-1"),
        },
    ];
    let (lib, state) = (root.join("lib"), root.join("state"));
    let report = make(&lib, &root.join("src"), &state, &shots);
    assert_eq!(report.counts().imported, 6, "{report:?}");
    assert_eq!(report.bursts.len(), 1, "{report:?}");
    let db = Db::open_at(&lib, &state).unwrap();
    let r = db.reader().unwrap();
    let entries = grid::entries(&r).unwrap();
    let ids: Vec<i64> = entries.iter().map(|e| e.id).collect();
    let rows = grid::rows(&r, &ids).unwrap();
    let marks: Vec<(u32, u32)> = rows.iter().map(|r| (r.versions, r.frames)).collect();
    assert_eq!(marks, [(1, 3), (2, 0), (1, 0)]);
    assert!(rows.iter().all(|r| r.file.is_some()));
}
