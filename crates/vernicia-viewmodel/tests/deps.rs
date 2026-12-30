//! Four dependency rules, checked on `cargo tree -e normal --target all`:
//!
//! - The view models and the core crates stay free of the widget toolkit (ARC-003): their trees have no gtk4, gdk,
//!   libadwaita or libshumate package. A prefix match also finds the -sys crates. glib and gio are allowed.
//! - The view models have no helper client: this crate has no vernicia-platform in its tree, and no direct
//!   vernicia-proto dependency (ARCHITECTURE.md, section 2). vernicia-core uses vernicia-proto. The app runs the
//!   helpers.
//! - No image codec in the UI process (ARC-003, ARC-010): the trees of `vernicia` and `vernicia-core` have no
//!   codec crate, no helper crate and no test kit. Each media crate of the app (gdk-pixbuf and GStreamer) is in an
//!   allow list with its reason.
//! - A build without the feature `vault` has no crate of the store of locked pictures (PKG-005).

use std::process::Command;

const TOOLKIT: &[&str] = &["gtk4", "gdk", "libadwaita", "libshumate"];

/// Crates that parse image or video bytes, and the crates that hold them. `zune-` is a prefix: each zune crate is a
/// codec or a part of one.
const CODECS: &[&str] = &[
    "image",
    "zune-",
    "jpeg-decoder",
    "png",
    "rawler",
    "jxl-oxide",
    "heifer",
    "heifer-",
    "kamadak-exif",
    "libheif-rs",
    "libheif-sys",
    "gif",
    "tiff",
    "webp",
    "mp4parse",
    "vernicia-decode",
    "vernicia-helper",
    "vernicia-testkit",
];

/// The media crates in the UI process: each package of `vernicia` that starts with one of these prefixes must be in
/// `UI_ALLOWED`. A GStreamer crate fails the check until it is reviewed.
const MEDIA: &[&str] = &["gdk-pixbuf", "gst"];

/// The allowed media crates of the UI process, with the reason.
const UI_ALLOWED: &[(&[&str], &str)] = &[(
    &["gdk-pixbuf", "gdk-pixbuf-sys"],
    "a dependency of gtk4 for icons and textures. vernicia never gives it the bytes of a photo",
)];

/// The package names in the normal dependency tree of `package`, for each target.
fn tree(package: &str) -> Vec<String> {
    tree_to(package, &[])
}

/// Only the direct dependencies.
const DIRECT: &[&str] = &["--depth", "1"];

/// [`tree`] with more arguments of `cargo tree`.
fn tree_to(package: &str, args: &[&str]) -> Vec<String> {
    let out = Command::new(env!("CARGO"))
        .args([
            "tree",
            "--offline",
            "-e",
            "normal",
            "--target",
            "all",
            "--prefix",
            "none",
            "-p",
            package,
        ])
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cannot start cargo");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).expect("cargo tree printed no UTF-8");
    assert!(
        text.starts_with(&format!("{package} ")),
        "unexpected cargo tree output: {text}"
    );
    let mut names: Vec<String> = text
        .lines()
        .filter_map(|l| l.split(' ').next())
        .map(String::from)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The packages of `names` that start with one of `prefixes`, or that equal one of `exact`.
fn matching(names: &[String], prefixes: &[&str], exact: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter(|n| prefixes.iter().any(|p| n.starts_with(p)) || exact.contains(&n.as_str()))
        .cloned()
        .collect()
}

fn toolkit_deps(package: &str) -> Vec<String> {
    matching(&tree(package), TOOLKIT, &[])
}

/// A name that ends with `-` is a prefix. Each other name must match exactly: `png` is a codec, `pngfoo` is not.
fn codec_deps(package: &str) -> Vec<String> {
    let (prefixes, exact): (Vec<&str>, Vec<&str>) = CODECS.iter().partition(|c| c.ends_with('-'));
    matching(&tree(package), &prefixes, &exact)
}

/// Each crate except the UI crate, the platform crate, the helper and the test tools (ARC-003).
#[test]
fn core_crates_have_no_toolkit_dependency() {
    for package in [
        "vernicia-viewmodel",
        "vernicia-core",
        "vernicia-decode",
        "vernicia-proto",
        "vernicia-ai",
    ] {
        assert_eq!(toolkit_deps(package), Vec::<String>::new(), "{package}");
    }
}

/// ARC-001: the UI uses GTK 4 and libadwaita. It is also the control: the same check finds the toolkit in the app
/// crate.
#[test]
fn check_finds_the_toolkit_in_the_app() {
    let found = toolkit_deps("vernicia");
    for f in ["gtk4", "gdk4", "libadwaita"] {
        assert!(found.iter().any(|l| l == f), "no {f} in {found:?}");
    }
}

/// The crates of the helper client. The app injects them: the view models never name them.
const HELPER_CLIENT: &[&str] = &["vernicia-platform", "vernicia-proto"];

#[test]
fn viewmodel_has_no_helper_client() {
    let direct = tree_to("vernicia-viewmodel", DIRECT);
    assert_eq!(matching(&direct, &[], HELPER_CLIENT), Vec::<String>::new());
    let all = tree("vernicia-viewmodel");
    assert!(!all.iter().any(|n| n == "vernicia-platform"), "{all:?}");
}

/// The control: the same checks find the helper client in the app.
#[test]
fn check_finds_the_helper_client_in_the_app() {
    let direct = tree_to("vernicia", DIRECT);
    assert_eq!(matching(&direct, &[], HELPER_CLIENT), HELPER_CLIENT);
    assert!(tree("vernicia").iter().any(|n| n == "vernicia-platform"));
}

#[test]
fn ui_process_has_no_codec() {
    for package in ["vernicia", "vernicia-core", "vernicia-platform"] {
        assert_eq!(codec_deps(package), Vec::<String>::new(), "{package}");
    }
}

/// The control: the same check finds the codecs in the helper.
#[test]
fn check_finds_the_codecs_in_the_helper() {
    let found = codec_deps("vernicia-helper");
    for c in [
        "image",
        "png",
        "rawler",
        "vernicia-decode",
        "vernicia-helper",
    ] {
        assert!(found.iter().any(|l| l == c), "no {c} in {found:?}");
    }
}

/// The media crates of `names` that are not in `UI_ALLOWED`.
fn media_not_allowed(names: &[String]) -> Vec<String> {
    let allowed: Vec<&str> = UI_ALLOWED
        .iter()
        .flat_map(|(n, _)| n.iter().copied())
        .collect();
    matching(names, MEDIA, &[])
        .into_iter()
        .filter(|n| !allowed.contains(&n.as_str()))
        .collect()
}

#[test]
fn ui_media_crates_are_allowed() {
    assert_eq!(media_not_allowed(&tree("vernicia")), Vec::<String>::new());
}

/// The control: the media check finds the image library of GTK in the app, and refuses a crate that is not in the list.
#[test]
fn check_finds_media_crates() {
    assert!(
        matching(&tree("vernicia"), MEDIA, &[])
            .iter()
            .any(|n| n == "gdk-pixbuf")
    );
    let video = vec!["gstreamer".to_owned()];
    assert_eq!(media_not_allowed(&video), video);
}

/// The crates that only the store of locked pictures needs.
const STORE: &[&str] = &["age", "age-core", "hpke", "ml-kem", "scrypt", "zeroize"];

/// PKG-005. The control: the normal tree has each of these crates.
#[test]
fn a_build_without_the_store_has_no_encryption_crate() {
    let small = tree_to("vernicia", &["--no-default-features"]);
    assert_eq!(matching(&small, &[], STORE), Vec::<String>::new());
    assert_eq!(matching(&tree("vernicia"), &[], STORE), STORE);
}

/// MED-020: HEVC has patents, so a distribution can build the helper without its decoder. AVIF stays. The control: the
/// normal tree has the decoder.
#[test]
fn a_build_without_heic_has_no_hevc_decoder() {
    const HEVC: &[&str] = &["heifer-hevc-dec"];
    let small = tree_to("vernicia-helper", &["--no-default-features"]);
    assert_eq!(matching(&small, &[], HEVC), Vec::<String>::new());
    assert_eq!(matching(&small, &[], &["heifer-av1-dec"]).len(), 1);
    assert_eq!(matching(&tree("vernicia-helper"), &[], HEVC), HEVC);
}
